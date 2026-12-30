"""OFREP static-context provider: one bulk evaluation per context, cached in memory."""

import json
import logging
import math
import queue
import random
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass, replace
from datetime import datetime, timezone
from typing import Any, Literal
from urllib.parse import urlsplit, urlunsplit

import httpx
from openfeature.evaluation_context import EvaluationContext
from openfeature.event import ProviderEventDetails
from openfeature.exception import (
    ErrorCode,
    FlagNotFoundError,
    GeneralError,
    InvalidContextError,
    OpenFeatureError,
    ParseError,
    ProviderNotReadyError,
    TargetingKeyMissingError,
    TypeMismatchError,
)
from openfeature.flag_evaluation import FlagResolutionDetails, FlagType, FlagValueType
from openfeature.hook import Hook
from openfeature.provider import AbstractProvider, Metadata

from ._types import ChangeDetectionMode, ChangeDetectionStatus, FlagshipEvaluationResponse
from .client import (
    FLAGSHIP_DEFAULT_BASE_URL,
    PUBLIC_FLAG_NOT_FOUND,
    BulkEvaluation,
    FlagshipClient,
    RateLimitedError,
    RetryAfterError,
    ServiceUnavailableError,
    _BadRequestError,
)
from .context import normalize_context
from .provider import _build_details
from .sse import (
    StreamAuthError,
    close_stream,
    inactivity_delay,
    last_modified,
    parse_sse_lines,
    settles_change,
    stream_urls,
)

__all__ = ["ChangeDetection", "FlagshipClientProvider", "StreamFallback"]

_logger = logging.getLogger("flagship")

ChangeDetection = Literal["sse", "polling", "none"]
StreamFallback = Literal["polling", "none"]

_DEFAULT_TIMEOUT = 10.0
_DEFAULT_INACTIVITY = 120.0
_COALESCE_SECONDS = 0.05
_HINT_RETRY_DELAYS = (1.0, 2.0, 4.0, 8.0, 16.0)
_RECONNECT_DELAY = 0.5
_MAX_RECONNECT_DELAY = 30.0
# A stream must stay open this long, or deliver an event, before the reconnect delay starts over.
_STABLE_STREAM_SECONDS = 10.0
_JOIN_TIMEOUT = 5.0

# Polling. Intervals below the minimum are raised to it.
_MIN_POLL_INTERVAL = 5.0
_FALLBACK_POLL_INTERVAL = 60.0
_PUBLIC_POLL_INTERVAL = 30.0
_POLL_JITTER = 0.1
_MAX_POLL_BACKOFF = 300.0
# Doublings beyond this cannot change a backoff that is capped at five minutes.
_MAX_BACKOFF_DOUBLINGS = 16
# Wait after an unexpected error in a background thread before it carries on.
_THREAD_ERROR_DELAY = 5.0
# While a public app has no public flags, poll this many times slower, and no faster than the minimum.
_NO_PUBLIC_FLAGS_FACTOR = 5.0
_NO_PUBLIC_FLAGS_MIN_INTERVAL = 120.0
# Consecutive failed stream attempts before the stream counts as unavailable.
_STREAM_FAILURES_BEFORE_FALLBACK = 2

_REASON_NO_CREDENTIALS = "no credentials"
_REASON_NO_STREAM = "no event stream advertised"
_REASON_STREAM_CAPACITY = "stream capacity reached"
_REASON_STREAM_UNAVAILABLE = "stream unavailable"
_REASON_NOT_INITIALIZED = "not initialized"
_REASON_AUTHORIZATION_FAILED = "authorization failed"
_REASON_EVALUATION_FAILED = "evaluation failed"

_NO_PUBLIC_FLAGS = (
    "This app has no public flags, or doesn't exist. Mark a flag public, check account_id and app_id, "
    "or pass auth_token to evaluate private flags."
)
_NO_PUBLIC_FLAGS_REMAIN = "No public flags remain"

_ERRORS: dict[str, Callable[[str], OpenFeatureError]] = {
    "FLAG_NOT_FOUND": FlagNotFoundError,
    "PARSE_ERROR": ParseError,
    "TYPE_MISMATCH": TypeMismatchError,
    "TARGETING_KEY_MISSING": TargetingKeyMissingError,
    "INVALID_CONTEXT": InvalidContextError,
}

_OPENED = object()


@dataclass(frozen=True)
class _Closed:
    """A stream connection ended. ``status`` is set when the server refused it."""

    status: int | None = None


@dataclass(frozen=True)
class _Snapshot:
    context_key: str
    flags: dict[str, dict[str, Any]]
    response_etag: str | None
    """The HTTP ``ETag`` of the response, sent as ``If-None-Match``."""
    configuration_version: str | None
    """``metadata.version``: the configuration these flags were evaluated with."""


@dataclass(frozen=True)
class _Hint:
    """A change event that has not been settled yet."""

    pending_configuration_version: str | None
    """The event's ``etag``, sent as ``flagConfigEtag``: the configuration that was announced."""
    last_modified: int | str | None
    superseded_configuration_version: str | None = None
    """The configuration version in use when the event arrived."""


class FlagshipClientProvider(AbstractProvider):
    """OpenFeature provider for one static evaluation context, such as a single user.

    It follows the OFREP static-context provider guideline: ``initialize`` evaluates
    every flag with one bulk request, and evaluations read only that cache.

    Access mode, fixed at construction (see :attr:`change_detection`):

    - ``app_id`` + ``account_id`` with credentials (``auth_token``, an ``Authorization``
      entry in ``headers``, or a ``headers_factory``): authenticated. Every flag.
    - ``app_id`` + ``account_id`` without credentials: public. Requests go to the app's
      public routes, which evaluate only flags marked public and offer no event stream.
    - ``endpoint`` (ending in ``/evaluate``) or ``ofrep_base_url`` (any OFREP server, up
      to but not including ``/ofrep``): proxied. The URL is used as given and treated as
      authenticated, because a proxy behind it may add credentials.
    - ``public=True``: public, whichever of these is configured. Set it when ``endpoint``
      or ``ofrep_base_url`` is a public URL. The URL is used as given, no ``Authorization``
      header is sent, no event stream is requested, and a ``401`` is not fatal. With
      ``app_id`` + ``account_id`` the public routes are used even if credentials are set.

    Change detection (``change_detection``):

    - ``"sse"`` (default): connect to every event stream the server advertises and
      refresh when notified. While there is no working stream, ``stream_fallback``
      decides what happens: ``"polling"`` polls every ``fallback_poll_interval`` seconds
      until a stream opens, ``"none"`` waits. It defaults to ``"polling"`` when either
      interval is set and to ``"none"`` otherwise. Without credentials there is never a
      stream, so ``"none"`` makes no background requests.
    - ``"polling"``: never open a stream; refresh every ``poll_interval`` seconds
      (``fallback_poll_interval`` when unset).
    - ``"none"``: refresh only on ``initialize`` and ``identify``.

    ``fallback_poll_interval`` defaults to 60 seconds, or 30 seconds without
    credentials. Both intervals have a 5 second minimum. Every poll goes to the same
    endpoint as every other request: authenticated with credentials, public without.

    The OpenFeature Python SDK does not tell providers when the evaluation context
    changes. Call :meth:`identify` with the new context and keep the OpenFeature
    context in sync. An evaluation whose non-empty context differs from the
    provider's context raises ``INVALID_CONTEXT`` rather than serving another
    context's cached values.
    """

    def __init__(
        self,
        *,
        app_id: str | None = None,
        account_id: str | None = None,
        endpoint: str | None = None,
        ofrep_base_url: str | None = None,
        public: bool = False,
        base_url: str = FLAGSHIP_DEFAULT_BASE_URL,
        auth_token: str | None = None,
        headers: Mapping[str, str] | None = None,
        headers_factory: Callable[[], dict[str, str]] | None = None,
        context: EvaluationContext | None = None,
        timeout: float = _DEFAULT_TIMEOUT,
        retries: int = 1,
        retry_delay: float = 1.0,
        change_detection: ChangeDetection = "sse",
        poll_interval: float | None = None,
        stream_fallback: StreamFallback | None = None,
        fallback_poll_interval: float | None = None,
        inactivity_delay: float | None = None,
        logging: bool = False,
    ) -> None:
        if change_detection not in ("sse", "polling", "none"):
            raise ValueError('Flagship: "change_detection" must be "sse", "polling", or "none"')
        if stream_fallback not in (None, "polling", "none"):
            raise ValueError('Flagship: "stream_fallback" must be "polling" or "none"')
        for name, value in (("poll_interval", poll_interval), ("fallback_poll_interval", fallback_poll_interval)):
            if value is not None and (not isinstance(value, (int, float)) or not math.isfinite(value) or value < 0):
                raise ValueError(f'Flagship: "{name}" must be 0 or greater')
        self._url_option = "ofrep_base_url" if ofrep_base_url is not None else "endpoint"
        if ofrep_base_url is not None:
            if app_id or endpoint:
                raise ValueError('Flagship: provide only one of "ofrep_base_url", "app_id", or "endpoint"')
            endpoint = _ofrep_endpoint(ofrep_base_url)
        self._client = FlagshipClient(
            app_id=app_id,
            account_id=account_id,
            endpoint=endpoint,
            base_url=base_url,
            auth_token=auth_token,
            headers=headers,
            headers_factory=headers_factory,
            timeout=timeout,
            retries=retries,
            retry_delay=retry_delay,
            _public=public,
        )
        if not self._client.bulk_endpoint:
            raise ValueError('Flagship: the static-context provider requires an endpoint ending in "/evaluate"')
        self._access = self._client.access
        self._public = self._access == "public"
        # An explicit URL may point at an app's public routes. There, as in public
        # access, a 401 means the app has no public flags, not that credentials failed.
        self._public_route = self._public or urlsplit(self._client.endpoint).path.endswith("/public/evaluate")
        self._initial_context = context
        self._change_detection: ChangeDetection = change_detection
        self._logging = logging
        # 0 means "unset" for both intervals.
        self._poll_interval = self._interval_option("poll_interval", poll_interval) if poll_interval else None
        # Polling is opt-in: setting an interval asks for it, unless stream_fallback says otherwise.
        self._stream_fallback: StreamFallback = stream_fallback or (
            "polling" if poll_interval or fallback_poll_interval else "none"
        )
        self._fallback_poll_interval = (
            self._interval_option("fallback_poll_interval", fallback_poll_interval)
            if fallback_poll_interval
            else self._poll_interval
            if self._poll_interval
            else _PUBLIC_POLL_INTERVAL
            if self._public
            else _FALLBACK_POLL_INTERVAL
        )
        if poll_interval and change_detection == "none":
            _logger.debug('[Flagship] "poll_interval" is ignored with change_detection="none"')
        self._inactivity_override = inactivity_delay

        self._context: EvaluationContext = EvaluationContext()
        self._snapshot: _Snapshot | None = None
        self._lock = threading.RLock()
        self._refresh_lock = threading.Lock()
        self._epoch = 0
        self._stop = threading.Event()
        self._poll_wake = threading.Event()
        self._threads: list[threading.Thread] = []
        self._session: _StreamSession | None = None
        # The newest change event that is not settled yet (see settles_change). It is kept
        # until a hinted refresh is answered, so an unconfirmed change is never dropped,
        # and while it is set an unhinted answer does not end the stale state.
        self._pending_hint: _Hint | None = None
        self._pause_timer: threading.Timer | None = None
        self._blocked_until = 0.0
        self._stale = False
        self._fatal = False
        # Non-fatal error state: no public flags, an invalid context, or a failed load
        # that polling is retrying. The next success ends it.
        self._error = False
        self._no_public_flags = False
        # The provider went stale because its stream is down. Unless polling stands in for the
        # stream, only a reopened stream ends that: a successful refresh does not.
        self._stream_down = False
        # OpenFeature was told the provider is not ready, so the next successful load must say it is.
        self._ready_due = False
        self._halted = False
        self._poll_failures = 0
        self._retry_at: float | None = None
        self._lost_reason: str | None = None
        self._proxy_warned = False
        self._status = ChangeDetectionStatus(
            access=self._access,
            mode="none",
            fallback=False,
            since=datetime.now(timezone.utc),
            reason=_REASON_NOT_INITIALIZED,
        )

        if self._public:
            refresh = (
                f"polling for changes every {_seconds(self._interval())} s instead of streaming"
                if self._polls_by_default()
                else "not refreshing in the background"
            )
            cause, remedy = "No credentials configured", "Pass auth_token"
            if public:
                cause, remedy = "Public access selected", "Remove public=True and pass auth_token"
                if auth_token or any(name.lower() == "authorization" for name in headers or {}):
                    _logger.warning("[Flagship] Credentials are not sent with public=True")
            _logger.info(
                "[Flagship] %s: evaluating public flags only, and %s. %s to evaluate every flag and stream changes.",
                cause,
                refresh,
                remedy,
            )

    @property
    def change_detection(self) -> ChangeDetectionStatus:
        """The access mode and how the provider currently learns that flags changed.

        ``mode`` is ``"stream"`` from the moment a response advertises event streams
        (including a brief reconnect), ``"polling"`` while the provider polls, and
        ``"none"`` when nothing refreshes in the background. ``fallback`` is true while
        polling stands in for a stream; ``reason`` says why there is no stream. Before
        ``initialize``, after a failed one that left nothing running, and after
        ``shutdown``, the status is ``"none"`` with the reason ``"not initialized"``;
        after the server rejects the credentials it is ``"none"`` with
        ``"authorization failed"``.
        """
        return self._status

    def get_metadata(self) -> Metadata:
        return Metadata(name="Flagship Client Provider")

    def get_provider_hooks(self) -> list[Hook]:
        return []

    def initialize(self, evaluation_context: EvaluationContext) -> None:
        """Evaluate every flag for the provider's context and start change detection.

        Uses ``context`` from the constructor when given, otherwise the context the
        OpenFeature SDK passes. Raises on failure, putting the provider in ``ERROR``.
        A provider that polls, or falls back to polling, keeps trying after a failure that
        may pass, and becomes ``READY`` on the first success. Without credentials that
        includes a ``401``, so a flag made public later is picked up without a restart.
        """
        self._load(self._initial_context if self._initial_context is not None else evaluation_context, initial=True)

    def identify(self, evaluation_context: EvaluationContext) -> None:
        """Re-evaluate every flag for a new context and reconnect change detection.

        The request is unconditional, so the previous context's ``ETag`` never
        validates the new context's results. On failure the cache is cleared and
        the exception propagates; a provider that polls retries as after
        :meth:`initialize`.
        """
        self._load(evaluation_context, initial=False)

    def shutdown(self) -> None:
        """Stop background work, clear the cache and close connections. ``initialize`` starts it again."""
        self._stop_background()
        self._client.close()
        with self._lock:
            self._snapshot = None
            self._stale = False
            self._fatal = False
            self._error = False
            self._lost_reason = None
            self._stream_down = False
            self._ready_due = False
            self._pending_hint = None
            self._set_status("none", False, _REASON_NOT_INITIALIZED)

    def pause(self) -> None:
        """Tell the provider the host became inactive, such as a backgrounded app.

        Event streams close after the effective inactivity delay: the constructor's
        ``inactivity_delay``, else the server's ``inactivityDelaySec``, else 120 s.
        Polling is not affected.
        """
        with self._lock:
            session = self._session
            if session is None or self._pause_timer is not None:
                return
            delay = self._inactivity_override or session.inactivity_delay or _DEFAULT_INACTIVITY
            timer = threading.Timer(delay, session.suspend)
            timer.daemon = True
            self._pause_timer = timer
        timer.start()

    def resume(self) -> None:
        """Tell the provider the host became active again.

        Reconnects a stream closed for inactivity with an unconditional refresh.
        Without a stream, revalidates the cache with ``If-None-Match`` unless
        ``change_detection`` is ``"none"``. Sends nothing after the server rejected the
        context (``400``), until :meth:`identify` supplies another.
        """
        with self._lock:
            if self._pause_timer is not None:
                self._pause_timer.cancel()
                self._pause_timer = None
            session = self._session
            if self._halted:
                return
        if session is not None:
            session.resume()
        elif self._change_detection != "none" and self._snapshot is not None and not self._fatal:
            self._refresh("revalidate")

    def resolve_boolean_details(
        self, flag_key: str, default_value: bool, evaluation_context: EvaluationContext | None = None
    ) -> FlagResolutionDetails[bool]:
        return self._resolve(FlagType.BOOLEAN, flag_key, default_value, evaluation_context)

    def resolve_string_details(
        self, flag_key: str, default_value: str, evaluation_context: EvaluationContext | None = None
    ) -> FlagResolutionDetails[str]:
        return self._resolve(FlagType.STRING, flag_key, default_value, evaluation_context)

    def resolve_integer_details(
        self, flag_key: str, default_value: int, evaluation_context: EvaluationContext | None = None
    ) -> FlagResolutionDetails[int]:
        return self._resolve(FlagType.INTEGER, flag_key, default_value, evaluation_context)

    def resolve_float_details(
        self, flag_key: str, default_value: float, evaluation_context: EvaluationContext | None = None
    ) -> FlagResolutionDetails[float]:
        return self._resolve(FlagType.FLOAT, flag_key, default_value, evaluation_context)

    def resolve_object_details(
        self,
        flag_key: str,
        default_value: Sequence[FlagValueType] | Mapping[str, FlagValueType],
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[Sequence[FlagValueType] | Mapping[str, FlagValueType]]:
        return self._resolve(FlagType.OBJECT, flag_key, default_value, evaluation_context)

    def _resolve(
        self,
        flag_type: FlagType,
        flag_key: str,
        default_value: Any,
        evaluation_context: EvaluationContext | None,
    ) -> FlagResolutionDetails[Any]:
        snapshot = self._snapshot
        if snapshot is None:
            raise ProviderNotReadyError("Flagship flags have not been evaluated for a context yet")
        if _has_values(evaluation_context) and _context_key(evaluation_context) != snapshot.context_key:
            raise InvalidContextError(
                "The evaluation context differs from the provider's static context; call identify() with it"
            )
        entry = snapshot.flags.get(flag_key)
        if entry is None:
            if self._public:
                raise FlagNotFoundError(PUBLIC_FLAG_NOT_FOUND)
            raise FlagNotFoundError(f'Flag "{flag_key}" was not returned by the bulk evaluation')
        error_code = entry.get("errorCode")
        if isinstance(error_code, str):
            details = entry.get("errorDetails")
            message = details if isinstance(details, str) else f'Flag "{flag_key}" evaluation failed'
            raise _ERRORS.get(error_code, GeneralError)(message)
        variant = entry.get("variant")
        reason = entry.get("reason")
        response = FlagshipEvaluationResponse(
            flag_key=flag_key,
            value=entry.get("value"),
            variant=variant if isinstance(variant, str) else "",
            reason=reason if isinstance(reason, str) else "DEFAULT",
            metadata=entry["metadata"] if isinstance(entry.get("metadata"), dict) else {},
        )
        return _build_details(flag_type, default_value, response)

    # ── Options and status ───────────────────────────────────────────────────

    def _interval_option(self, name: str, value: float) -> float:
        if value >= _MIN_POLL_INTERVAL:
            return float(value)
        _logger.warning(
            '[Flagship] "%s" of %s s is below the %s s minimum; using %s s',
            name,
            _seconds(value),
            _seconds(_MIN_POLL_INTERVAL),
            _seconds(_MIN_POLL_INTERVAL),
        )
        return _MIN_POLL_INTERVAL

    def _interval(self) -> float:
        """The polling interval in use: ``poll_interval`` for chosen polling, else the fallback's."""
        if self._change_detection == "polling" and self._poll_interval is not None:
            return self._poll_interval
        return self._fallback_poll_interval

    def _polls_by_default(self) -> bool:
        """Whether the provider polls when no stream is, or can be, available."""
        return self._change_detection == "polling" or (
            self._change_detection == "sse" and self._stream_fallback == "polling"
        )

    def _set_running_status(self, streams_advertised: bool = False) -> None:
        """Set the status of a provider whose background work has just started.

        With credentials and ``"sse"``, a response that advertised no stream is
        reported by :meth:`_stream_lost` instead.
        """
        if self._change_detection == "polling":
            self._set_status("polling", False, None)
        elif self._change_detection == "none":
            self._set_status("none", False, None)
        elif self._public:
            # No stream is possible, so the fallback stands in from the start.
            polling = self._stream_fallback == "polling"
            self._set_status("polling" if polling else "none", polling, _REASON_NO_CREDENTIALS)
        elif streams_advertised:
            self._set_status("stream", False, None)

    def _set_status(self, mode: ChangeDetectionMode, fallback: bool, reason: str | None) -> None:
        current = self._status
        if (current.mode, current.fallback, current.reason) != (mode, fallback, reason):
            self._status = ChangeDetectionStatus(
                access=self._access, mode=mode, fallback=fallback, since=datetime.now(timezone.utc), reason=reason
            )

    def _poll_active(self) -> bool:
        """Whether the poll timer should run now."""
        if self._change_detection == "polling":
            return True
        if self._change_detection != "sse" or self._stream_fallback != "polling":
            return False
        return self._public or self._lost_reason is not None

    def _stream_lost(self, reason: str, epoch: int) -> None:
        """Record that there is no working stream and start the fallback."""
        with self._lock:
            if epoch != self._epoch or self._change_detection != "sse" or self._public or self._fatal:
                return
            if self._lost_reason is not None:
                return
            self._lost_reason = reason
            polling = self._stream_fallback == "polling"
            self._set_status("polling" if polling else "none", polling, reason)
            proxy_hint = self._access == "proxied" and reason == _REASON_NO_STREAM
            warn_proxy = proxy_hint and not self._proxy_warned
            self._proxy_warned = self._proxy_warned or proxy_hint
            wake = self._poll_wake
        every = _seconds(self._fallback_poll_interval)
        if warn_proxy:
            _logger.warning(
                "[Flagship] The response from %s advertised no event stream, so %s. If this is a proxy, "
                "forward the Flagship-Event-Stream and Origin headers and return the body unchanged.",
                self._url_option,
                f"changes are polled every {every} s" if polling else "changes are not picked up",
            )
        elif not proxy_hint:
            _logger.warning(
                "[Flagship] Real-time updates are unavailable (%s). %s",
                reason,
                f"Polling every {every} s until they resume."
                if polling
                else 'Not polling, because stream_fallback is "none".',
            )
        wake.set()

    def _stream_opened(self, epoch: int) -> None:
        """Record that every advertised stream is open and stop the fallback."""
        with self._lock:
            if epoch != self._epoch or self._change_detection != "sse" or self._fatal:
                return
            resumed = self._lost_reason is not None
            self._lost_reason = None
            recovered, self._stream_down = self._stream_down and self._pending_hint is None, False
            self._set_status("stream", False, None)
            wake = self._poll_wake
        if resumed:
            _logger.info("[Flagship] Real-time updates resumed.")
        if recovered:
            self._recover()
        wake.set()

    def _detach(self, session: "_StreamSession") -> None:
        with self._lock:
            if self._session is session:
                self._session = None

    # ── Loading and background work ──────────────────────────────────────────

    def _load(self, evaluation_context: EvaluationContext, *, initial: bool) -> None:
        self._stop_background()
        self._client._reopen()
        with self._lock:
            self._epoch += 1
            epoch = self._epoch
            previous = self._snapshot
            self._snapshot = None
            self._context = evaluation_context
            self._pending_hint = None
            # Kept until a load succeeds: this one may fail and leave OpenFeature's state as it was.
            self._ready_due = self._ready_due or self._stale or self._fatal or self._error
            self._stale = False
            self._stream_down = False
            self._fatal = False
            self._error = False
            self._no_public_flags = False
            self._halted = False
            self._poll_failures = 0
            self._retry_at = None
            self._lost_reason = None
            # Nothing refreshes in the background until this load is answered.
            self._set_status("none", False, _REASON_NOT_INITIALIZED)
            self._stop = threading.Event()
            self._poll_wake = threading.Event()
        try:
            result = self._fetch("discover")
        except Exception as error:
            self._log("[Flagship] Bulk evaluation failed during %s", "initialization" if initial else "identify")
            if initial and epoch == self._epoch:
                self._ready_due = True
            no_public_flags = isinstance(error, StreamAuthError) and error.status == 401 and self._public_route
            rejected = isinstance(error, StreamAuthError) and not no_public_flags
            may_pass = not rejected and self._polls_by_default()
            if isinstance(error, _BadRequestError) or not (self._public or no_public_flags or may_pass):
                raise
            # Polling picks up the service coming back without a restart. On the public routes
            # nothing is fatal, so it also picks up a flag being made public.
            with self._lock:
                if epoch != self._epoch:
                    raise
                self._error = True
                if no_public_flags:
                    self._no_public_flags = True
                    self._snapshot = _Snapshot(_context_key(evaluation_context), {}, None, None)
                else:
                    self._note_failure(error)
                self._set_running_status()
            if not self._public and self._change_detection == "sse":
                # The public routes advertise no stream. Otherwise the next success looks for one.
                self._stream_lost(_REASON_NO_STREAM if no_public_flags else _REASON_EVALUATION_FAILED, epoch)
            with self._lock:
                if epoch == self._epoch:
                    self._start_polling(epoch)
            if no_public_flags:
                raise GeneralError(_NO_PUBLIC_FLAGS) from error
            raise
        if result is None:
            raise ParseError("Unexpected 304 for an unconditional bulk evaluation")
        with self._lock:
            if epoch != self._epoch:
                return
            self._snapshot = _snapshot(evaluation_context, result)
            # After initialize(), the OpenFeature SDK reports READY itself.
            ready_due, self._ready_due = self._ready_due and not initial, False
        if ready_due:
            # Before background work starts, so that nothing it reports is overridden.
            self.emit_provider_ready(ProviderEventDetails())
        with self._lock:
            if epoch != self._epoch:
                return
            stop = self._stop
            streaming = self._change_detection == "sse" and not self._public
            advertised = streaming and bool(stream_urls(result.event_streams, self._client.bulk_endpoint or ""))
            self._set_running_status(advertised)
            if advertised:
                self._session = _StreamSession(self, epoch, stop, result.event_streams)
                self._start(self._session.run, "flagship-event-streams")
            elif streaming:
                self._stream_lost(_REASON_NO_STREAM, epoch)
            self._start_polling(epoch)
        if not initial:
            self._emit_changed(previous, self._snapshot)

    def _start_polling(self, epoch: int) -> None:
        if self._polls_by_default():
            stop, wake = self._stop, self._poll_wake
            # The loop reads the current state when it starts; earlier wake-ups are spent.
            wake.clear()
            self._start(lambda: self._poll_loop(epoch, stop, wake), "flagship-poll")

    def _start(self, target: Callable[[], None], name: str) -> None:
        thread = threading.Thread(target=target, name=name, daemon=True)
        self._threads.append(thread)
        thread.start()

    def _stop_background(self) -> None:
        with self._lock:
            self._epoch += 1
            self._stop.set()
            self._poll_wake.set()
            if self._pause_timer is not None:
                self._pause_timer.cancel()
                self._pause_timer = None
            session, self._session = self._session, None
            threads, self._threads = self._threads, []
        if session is not None:
            session.close()
        current = threading.current_thread()
        for thread in threads:
            if thread is not current and thread.is_alive():
                thread.join(timeout=_JOIN_TIMEOUT)

    def _poll_loop(self, epoch: int, stop: threading.Event, wake: threading.Event) -> None:
        """Poll while polling is chosen or stands in for a stream; idle otherwise."""
        while not stop.is_set() and epoch == self._epoch:
            delay = self._next_poll_delay()
            woken = self._poll_wait(wake, delay)
            if stop.is_set() or epoch != self._epoch:
                return
            if woken:
                # Something changed (a stream opened or was lost): work out the wait again.
                wake.clear()
                continue
            try:
                self._poll(epoch)
            except Exception as error:
                # Nothing may end this thread but shutdown: without it, changes go unseen.
                self._log("[Flagship] Unexpected error while polling: %s", error)
                if stop.wait(_THREAD_ERROR_DELAY):
                    return

    def _poll(self, epoch: int) -> None:
        """Make one poll. With no stream session to do it, the poll carries a pending hint."""
        with self._lock:
            hint = self._pending_hint if self._session is None else None
        if hint is None:
            self._refresh("revalidate", epoch=epoch)
            return
        # The session that received the change event is gone (streams stopped being
        # advertised). Ask for the announced version once more; whatever the server
        # answers is its current state, so the hint is settled either way.
        if self._refresh("hint", hint, epoch=epoch) is not False and self._pending_hint is hint:
            self._pending_hint = None

    def _poll_wait(self, wake: threading.Event, delay: float | None) -> bool:
        """Wait for the next poll. Returns ``True`` when woken early."""
        return wake.wait(delay)

    def _next_poll_delay(self) -> float | None:
        """Seconds until the next poll, or ``None`` while there is nothing to poll for."""
        with self._lock:
            if self._fatal or self._halted or not self._poll_active():
                return None
            if self._retry_at is not None:
                # The server said when to come back.
                return max(0.0, self._retry_at - time.monotonic())
            interval = self._interval()
            slow = self._no_public_flags
            if slow:
                delay = max(interval * _NO_PUBLIC_FLAGS_FACTOR, _NO_PUBLIC_FLAGS_MIN_INTERVAL)
            elif self._poll_failures:
                delay = self._backoff()
            else:
                delay = interval
        delay *= 1 - _POLL_JITTER + 2 * _POLL_JITTER * random.random()
        if slow and delay < _NO_PUBLIC_FLAGS_MIN_INTERVAL:
            # The minimum holds after jitter: reflect the delay above it rather than
            # clamping, so clients stay spread out.
            delay = 2 * _NO_PUBLIC_FLAGS_MIN_INTERVAL - delay
        return delay

    def _backoff(self) -> float:
        """Exponential backoff from the polling interval, capped at five minutes."""
        interval = self._interval()
        doublings = min(max(self._poll_failures, 1) - 1, _MAX_BACKOFF_DOUBLINGS)
        return max(interval, min(_MAX_POLL_BACKOFF, interval * 2**doublings))

    def _fetch(
        self, kind: Literal["discover", "hint", "revalidate"], hint: _Hint | None = None
    ) -> BulkEvaluation | None:
        """``discover`` is unconditional and requests streams; ``hint`` forwards event
        metadata; ``revalidate`` sends the stored ``ETag``."""
        wait = self._blocked_until - time.monotonic()
        if wait > 0:
            raise RateLimitedError("Bulk evaluation is rate limited until the Retry-After time", wait)
        snapshot = self._snapshot
        etag = snapshot.response_etag if snapshot is not None else None
        session = self._session
        wants_stream = self._change_detection == "sse" and (session is None or not session.connected)
        try:
            if kind == "discover":
                return self._client.fetch_bulk(self._context, request_event_stream=self._change_detection == "sse")
            if kind == "hint":
                return self._client.fetch_bulk(
                    self._context,
                    if_none_match=etag,
                    flag_config_etag=hint.pending_configuration_version if hint else None,
                    flag_config_last_modified=hint.last_modified if hint else None,
                )
            return self._client.fetch_bulk(self._context, if_none_match=etag, request_event_stream=wants_stream)
        except RetryAfterError as error:
            if error.retry_after is not None:
                self._blocked_until = time.monotonic() + error.retry_after
            raise

    def _refresh(
        self,
        kind: Literal["discover", "hint", "revalidate"],
        hint: _Hint | None = None,
        notification: bool = False,
        epoch: int | None = None,
    ) -> BulkEvaluation | None | bool:
        """Apply one refresh. Returns the result (``None`` for 304), or ``False`` on failure."""
        epoch = self._epoch if epoch is None else epoch
        if self._fatal:
            return False
        with self._refresh_lock:
            try:
                result = self._fetch(kind, hint)
            except Exception as error:
                if epoch == self._epoch:
                    self._refresh_failed(error)
                return False
            with self._lock:
                if epoch != self._epoch:
                    return False
                previous = self._snapshot
                if result is not None:
                    self._snapshot = _snapshot(self._context, result)
                current = self._snapshot
                pending = self._pending_hint
                if pending is not None and (
                    (
                        hint is pending
                        and (
                            pending.pending_configuration_version is None
                            or (
                                result is not None
                                and settles_change(
                                    pending.pending_configuration_version,
                                    result.version,
                                    result.etag,
                                    pending.superseded_configuration_version,
                                )
                            )
                        )
                    )
                    or (current is not None and current.configuration_version == pending.pending_configuration_version)
                ):
                    pending = self._pending_hint = None
                self._poll_failures = 0
                self._retry_at = None
                self._no_public_flags = False
                self._halted = False
            # An answer to a refresh that did not carry the pending hint may predate the
            # announced change, so it does not make the provider ready again.
            if pending is None or hint is pending:
                self._recover()
            if result is not None:
                # A poll reports only evaluations that changed; a stream event is always reported.
                self._emit_changed(previous, current, force=notification, version=kind != "revalidate")
                if self._change_detection == "sse" and not self._public:
                    self._discovered(kind, result, epoch)
            return result

    def _discovered(self, kind: str, result: BulkEvaluation, epoch: int) -> None:
        """Connect to streams advertised by a response received while there was none."""
        if not stream_urls(result.event_streams, self._client.bulk_endpoint or ""):
            with self._lock:
                if epoch == self._epoch and self._lost_reason == _REASON_EVALUATION_FAILED:
                    # The load that failed can now tell why there is no stream.
                    self._lost_reason = None
                    self._stream_lost(_REASON_NO_STREAM, epoch)
            return
        with self._lock:
            if epoch != self._epoch:
                return
            session = self._session
            if session is None:
                self._session = _StreamSession(self, epoch, self._stop, result.event_streams)
                self._start(self._session.run, "flagship-event-streams")
                return
        if kind == "revalidate" and not session.connected and not session.suspended:
            # A poll doubles as stream discovery: hand the fresh descriptors to the
            # session that is waiting to retry, so it connects at once.
            session.offer(result.event_streams)

    def _refresh_failed(self, error: Exception) -> None:
        """Apply the failure rules shared by polls, stream-driven refreshes and rediscovery."""
        if isinstance(error, StreamAuthError):
            if error.status == 401 and self._public_route:
                self._no_public_flags_remain()
                return
            if not self._public:
                self._fail(str(error))
                return
        if isinstance(error, _BadRequestError):
            # The context is invalid: nothing changes until identify() supplies another.
            with self._lock:
                self._halted = True
                already = self._error
                self._error = True
                self._stale = False
            self._log("[Flagship] Refresh rejected: %s", error)
            if not already:
                self.emit_provider_error(ProviderEventDetails(message=str(error), error_code=ErrorCode.GENERAL))
            return
        self._mark_stale(self._note_failure(error))

    def _note_failure(self, error: Exception) -> str:
        """Schedule the next poll after a transient failure and describe it."""
        with self._lock:
            self._poll_failures += 1
            wait = error.retry_after if isinstance(error, RetryAfterError) else None
            if wait is not None:
                self._retry_at = time.monotonic() + wait
            else:
                self._retry_at = None
                wait = self._backoff()
        if isinstance(error, ServiceUnavailableError):
            what = "Public evaluation is disabled for this app" if self._public else "Service unavailable"
            return f"{what}; retrying in {_seconds(wait)} s"
        if isinstance(error, RateLimitedError):
            return f"Rate limited; retrying in {_seconds(wait)} s"
        return str(error)

    def _no_public_flags_remain(self) -> None:
        """The public route answered 401 after a success: the flags are no longer public."""
        with self._lock:
            if self._no_public_flags:
                # A wait set by an earlier 429 or 503 is over; keep polling at the slow interval.
                self._poll_failures = 0
                self._retry_at = None
                return
            self._no_public_flags = True
            self._error = True
            self._stale = False
            self._poll_failures = 0
            self._retry_at = None
            self._snapshot = _Snapshot(_context_key(self._context), {}, None, None)
        self._log("[Flagship] %s; cleared cached flags", _NO_PUBLIC_FLAGS_REMAIN)
        self.emit_provider_error(ProviderEventDetails(message=_NO_PUBLIC_FLAGS_REMAIN, error_code=ErrorCode.GENERAL))

    def _emit_changed(
        self, previous: _Snapshot | None, current: _Snapshot | None, *, force: bool = False, version: bool = True
    ) -> None:
        if current is None:
            return
        old = previous.flags if previous is not None else {}
        changed = sorted(key for key in set(old) | set(current.flags) if old.get(key) != current.flags.get(key))
        version_changed = (
            version
            and previous is not None
            and current.configuration_version is not None
            and current.configuration_version != previous.configuration_version
        )
        if force or changed or version_changed:
            self.emit_provider_configuration_changed(ProviderEventDetails(flags_changed=changed or None))

    def _mark_stale(self, message: str) -> None:
        self._log("[Flagship] Refresh failed; keeping cached flags: %s", message)
        if self._stale or self._fatal or self._error or self._snapshot is None:
            return
        self._stale = True
        self.emit_provider_stale(ProviderEventDetails(message=message))

    def _stream_interrupted(self) -> None:
        """Go stale because the stream is down, unless polling keeps the cache current without it."""
        with self._lock:
            if self._lost_reason is not None and self._stream_fallback == "polling":
                return
            self._stream_down = True
        self._mark_stale("Configuration stream interrupted")

    def _recover(self) -> None:
        with self._lock:
            if not self._stale and not self._error:
                return
            polled = self._lost_reason is not None and self._stream_fallback == "polling"
            if self._stream_down and not polled:
                return
            self._stale = False
            self._error = False
            self._ready_due = False
        self.emit_provider_ready(ProviderEventDetails())

    def _fail(self, message: str) -> None:
        """Stop background refreshes after the server rejects the credentials."""
        self._fatal = True
        with self._lock:
            self._stop.set()
            self._poll_wake.set()
            session, self._session = self._session, None
            self._lost_reason = None
            self._set_status("none", False, _REASON_AUTHORIZATION_FAILED)
        if session is not None:
            session.close()
        self.emit_provider_error(ProviderEventDetails(message=message, error_code=ErrorCode.PROVIDER_FATAL))

    def _log(self, message: str, *args: Any) -> None:
        if self._logging:
            _logger.warning(message, *args)


class _StreamSession:
    """Holds every advertised event stream open and turns their hints into refreshes.

    Stream URLs carry short-lived credentials, so a dropped connection is replaced by
    rediscovering fresh descriptors, never by reopening an old URL. Descriptors handed
    over by a poll (:meth:`offer`) are accepted only while the session is waiting to
    retry, so they are always used at once.
    """

    def __init__(
        self, provider: FlagshipClientProvider, epoch: int, stop: threading.Event, descriptors: list[dict[str, object]]
    ) -> None:
        self._provider = provider
        self._epoch = epoch
        self._stop = stop
        self._descriptors: list[dict[str, object]] | None = descriptors
        self._lock = threading.Lock()
        self._responses: list[httpx.Response] = []
        # Whether the last connection stayed open long enough, or delivered an event.
        self._stable = False
        self._suspended = threading.Event()
        self._wake = threading.Event()
        self._retry_now = threading.Event()
        self._waiting = False
        self._delay = _RECONNECT_DELAY
        self._failures = 0
        self._attempt = 0
        self._retry_at = 0.0
        self.connected = False
        self.inactivity_delay = inactivity_delay(descriptors)

    def run(self) -> None:
        self._delay = _RECONNECT_DELAY
        self._failures = 0
        while self._active():
            try:
                if not self._cycle():
                    return
            except Exception as error:
                # Nothing may end this thread but shutdown: without it, the stream is
                # never reconnected.
                self._provider._log("[Flagship] Unexpected error in the event stream session: %s", error)
                if self._stop.wait(_THREAD_ERROR_DELAY):
                    return

    def _cycle(self) -> bool:
        """Make one connection attempt and wait before the next. Returns ``False`` to end the session."""
        provider = self._provider
        if self._suspended.is_set():
            self._wake.wait(0.5)
            self._wake.clear()
            return True
        with self._lock:
            descriptors, self._descriptors = self._descriptors, None
        self._retry_now.clear()
        discovered = descriptors is not None
        if descriptors is None:
            result = provider._refresh("discover", epoch=self._epoch)
            discovered = isinstance(result, BulkEvaluation)
            descriptors = result.event_streams if isinstance(result, BulkEvaluation) else []
        # Rediscovery is unhinted, so a hint that is still pending is retried here too.
        self._refresh_pending()
        urls = stream_urls(descriptors, provider._client.bulk_endpoint or "")
        outcome = "unadvertised" if discovered else "failed"
        if urls:
            self.inactivity_delay = inactivity_delay(descriptors) or self.inactivity_delay
            outcome = self._listen(urls)
        if not self._active() or self._suspended.is_set():
            return True
        if outcome == "opened":
            # A stream that was open and dropped is not a failure; failed reconnects are.
            self._failures = 0
            if self._stable:
                self._delay = _RECONNECT_DELAY
        else:
            self._failures += 1
        if outcome == "unadvertised":
            provider._stream_lost(_REASON_NO_STREAM, self._epoch)
            if provider._stream_fallback == "polling":
                # Nothing to reconnect to: polls rediscover (and carry a hint that is
                # still pending), and a later response that advertises streams starts
                # a new session.
                provider._detach(self)
                return False
        elif outcome == "rate_limited":
            provider._stream_lost(_REASON_STREAM_CAPACITY, self._epoch)
        elif self._failures >= _STREAM_FAILURES_BEFORE_FALLBACK:
            provider._stream_lost(_REASON_STREAM_UNAVAILABLE, self._epoch)
        provider._stream_interrupted()
        with self._lock:
            self._waiting = True
        try:
            self._retry_now.wait(self._delay * (0.75 + random.random() * 0.5))
        finally:
            with self._lock:
                self._waiting = False
        if self._stop.is_set():
            return False
        self._delay = min(_MAX_RECONNECT_DELAY, self._delay * 2)
        return True

    @property
    def suspended(self) -> bool:
        return self._suspended.is_set()

    def offer(self, descriptors: list[dict[str, object]]) -> None:
        """Use freshly discovered descriptors for the next connection attempt, without waiting."""
        with self._lock:
            if not self._waiting:
                # A connection attempt is under way. By the time these could be used
                # they may have expired, so the session rediscovers instead.
                return
            self._descriptors = descriptors
        self._retry_now.set()

    def suspend(self) -> None:
        """Close the streams for inactivity; :meth:`resume` reconnects them."""
        self._suspended.set()
        with self._lock:
            # Resuming reconnects with fresh descriptors.
            self._descriptors = None
        self._close_responses()

    def resume(self) -> None:
        if not self._suspended.is_set():
            return
        self._suspended.clear()
        self._wake.set()

    def close(self) -> None:
        self._stop.set()
        self._wake.set()
        self._retry_now.set()
        self._close_responses()

    def _active(self) -> bool:
        return not self._stop.is_set() and self._epoch == self._provider._epoch

    def _listen(self, urls: list[str]) -> str:
        """Hold every stream until one ends.

        Returns ``"opened"`` when all of them connected, ``"rate_limited"`` when one
        was refused with ``429``, and ``"failed"`` otherwise.
        """
        # Each connection attempt has its own queue, so a reader that outlives its attempt
        # cannot end the next one.
        events: queue.Queue[object] = queue.Queue()
        readers = [threading.Thread(target=self._read, args=(url, events), daemon=True) for url in urls]
        self._stable = False
        opened_at: float | None = None
        for reader in readers:
            reader.start()
        opened = 0
        outcome = "failed"
        try:
            # Checking for a pause here too means it doesn't depend on every reader noticing the close.
            while self._active() and not self._suspended.is_set():
                timeout = 0.5
                if self._provider._pending_hint is not None:
                    timeout = min(timeout, max(0.0, self._retry_at - time.monotonic()))
                try:
                    item = events.get(timeout=timeout)
                except queue.Empty:
                    if self._provider._pending_hint is not None and time.monotonic() >= self._retry_at:
                        self._refresh_pending()
                    continue
                hint: _Hint | None = None
                closed: _Closed | None = None
                # Coalesce bursts, including one change announced on several streams.
                deadline = time.monotonic()
                while True:
                    if isinstance(item, _Closed):
                        closed = item
                        break
                    if item is _OPENED:
                        opened += 1
                        if opened == len(urls):
                            outcome = "opened"
                            opened_at = time.monotonic()
                            self.connected = True
                            self._provider._stream_opened(self._epoch)
                    elif isinstance(item, _Hint):
                        if hint is None:
                            deadline = time.monotonic() + _COALESCE_SECONDS
                        hint = item
                        self._stable = True
                    remaining = deadline - time.monotonic()
                    if hint is None or remaining <= 0:
                        break
                    try:
                        item = events.get(timeout=remaining)
                    except queue.Empty:
                        break
                if hint is not None:
                    if not self._active():
                        return outcome
                    # A newer event replaces a hint that is still waiting to be confirmed.
                    applied = self._provider._snapshot
                    self._provider._pending_hint = replace(
                        hint,
                        superseded_configuration_version=applied.configuration_version if applied else None,
                    )
                    self._attempt = 0
                    self._refresh_pending()
                if closed is not None:
                    if closed.status == 429 and outcome != "opened":
                        outcome = "rate_limited"
                    return outcome
            return outcome
        finally:
            if opened_at is not None and time.monotonic() - opened_at >= _STABLE_STREAM_SECONDS:
                self._stable = True
            self.connected = False
            self._close_responses()
            for reader in readers:
                reader.join(timeout=_JOIN_TIMEOUT)

    def _refresh_pending(self) -> None:
        """Make one hinted refresh attempt and schedule the next one if it is still needed.

        A refresh the server did not answer (5xx after the client's retries, a network
        error, a rate limit) keeps the hint and is retried with capped backoff for as
        long as the session lives. A refresh that was answered with the version already
        in use is retried a bounded number of times, then the answer is accepted.
        """
        provider = self._provider
        hint = provider._pending_hint
        if hint is None:
            return
        attempt = self._attempt
        self._attempt += 1
        result = provider._refresh("hint", hint, notification=attempt == 0, epoch=self._epoch)
        if provider._pending_hint is not hint:
            return
        if result is not False and attempt >= len(_HINT_RETRY_DELAYS):
            provider._pending_hint = None
            return
        self._retry_at = time.monotonic() + _HINT_RETRY_DELAYS[min(attempt, len(_HINT_RETRY_DELAYS) - 1)]

    def _read(self, url: str, events: "queue.Queue[object]") -> None:
        client = self._provider._client
        timeout = httpx.Timeout(None, connect=client.timeout if client.timeout > 0 else _DEFAULT_TIMEOUT)
        status: int | None = None
        try:
            with client._sync_client.stream(
                "GET", url, headers={"Accept": "text/event-stream"}, timeout=timeout, follow_redirects=False
            ) as response:
                content_type = response.headers.get("content-type", "").lower()
                if response.status_code != 200 or not content_type.startswith("text/event-stream"):
                    status = response.status_code
                    return
                with self._lock:
                    self._responses.append(response)
                if not self._active() or self._suspended.is_set():
                    # The session was closed or suspended while this connection was being
                    # made, after the open ones were closed. Leaving closes this one too.
                    return
                events.put(_OPENED)
                for message in parse_sse_lines(response.iter_lines()):
                    etag = message.get("etag")
                    events.put(
                        _Hint(
                            pending_configuration_version=etag if isinstance(etag, str) else None,
                            last_modified=last_modified(message.get("lastModified")),
                        )
                    )
        except Exception:
            # Stream URLs carry credentials, so the error (which may include the URL) is not logged.
            pass
        finally:
            events.put(_Closed(status))

    def _close_responses(self) -> None:
        with self._lock:
            responses, self._responses = self._responses, []
        for response in responses:
            close_stream(response)


def _seconds(value: float) -> str:
    return f"{value:g}"


def _ofrep_endpoint(base: str) -> str:
    parts = urlsplit(base)
    if parts.scheme not in ("http", "https") or not parts.netloc:
        raise ValueError(f'Flagship: "ofrep_base_url" must be an absolute http or https URL: {base}')
    return urlunsplit((parts.scheme, parts.netloc, parts.path.rstrip("/") + "/evaluate", "", ""))


def _has_values(context: EvaluationContext | None) -> bool:
    return context is not None and (bool(context.targeting_key) or bool(context.attributes))


def _context_key(context: EvaluationContext | None) -> str:
    return json.dumps(normalize_context(context).values, sort_keys=True, separators=(",", ":"), default=str)


def _snapshot(context: EvaluationContext, result: BulkEvaluation) -> _Snapshot:
    return _Snapshot(
        context_key=_context_key(context),
        flags=result.flags,
        response_etag=result.etag,
        configuration_version=result.version,
    )
