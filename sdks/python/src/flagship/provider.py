import json
import logging
import math
import random
import threading
import time
from collections.abc import Callable, Hashable, Mapping, Sequence
from dataclasses import replace
from datetime import datetime, timezone
from typing import Any

import httpx
from cachetools import TTLCache
from openfeature.evaluation_context import EvaluationContext
from openfeature.event import ProviderEventDetails
from openfeature.exception import (
    FlagNotFoundError,
    GeneralError,
    ParseError,
    ProviderNotReadyError,
    TypeMismatchError,
)
from openfeature.flag_evaluation import (
    FlagResolutionDetails,
    FlagType,
    FlagValueType,
    Reason,
)
from openfeature.hook import Hook
from openfeature.provider import AbstractProvider, Metadata

from ._evaluate import FlagConfigError, evaluate_flag
from ._metadata import to_flag_metadata
from ._types import ChangeDetectionMode, ChangeDetectionStatus, FlagshipEvaluationResponse
from .client import FLAGSHIP_DEFAULT_BASE_URL, FlagshipClient, _BadRequestError, resolve_definitions_endpoint
from .context import normalize_context
from .sse import StreamAuthError, close_stream, parse_sse_lines, settles_change, stream_url

__all__ = ["FlagshipServerProvider"]

_logger = logging.getLogger("flagship")

_DEFAULT_REFRESH_INTERVAL = 30.0
_REFRESH_JOIN_TIMEOUT = 5.0
_RECONNECT_DELAY = 0.5
# A stream must stay open this long, or deliver an event, before the reconnect delay starts over.
_STABLE_STREAM_SECONDS = 10.0
# Waits after each failed attempt to apply a configuration event.
_EVENT_RETRY_DELAYS = (1.0, 2.0, 4.0, 8.0, 16.0)
# How often an event the server could not confirm is retried once those attempts run out.
_PENDING_RETRY_INTERVAL = 30.0

_NO_CREDENTIALS = "no credentials"
_NOT_INITIALIZED = "not initialized"
_STREAM_UNAVAILABLE = "stream unavailable"


class _NotPropagatedError(GeneralError):
    """The server answered, but with a version other than the one an event announced."""


def _answered(error: Exception) -> bool:
    """Whether a failed refresh got a definite answer, as opposed to 5xx or a network error."""
    return isinstance(error, (_NotPropagatedError, FlagNotFoundError, StreamAuthError, ParseError, _BadRequestError))


_TYPE_MAP: dict[FlagType, type | tuple[type, ...]] = {
    FlagType.BOOLEAN: bool,
    FlagType.STRING: str,
    FlagType.INTEGER: int,
    FlagType.FLOAT: float,
    FlagType.OBJECT: (dict, list),
}


class FlagshipServerProvider(AbstractProvider):
    """OpenFeature server-side provider for Cloudflare Flagship (HTTP mode).

    Provide either ``app_id`` + ``account_id`` or ``endpoint``::

        provider = FlagshipServerProvider(
            app_id="app-abc123",
            account_id="acct-456",
            auth_token="token",
        )

    For dynamic credentials (e.g. rotating JWTs), pass ``headers_factory``
    instead of ``auth_token``; it is invoked once per request.

    Set ``logging=True`` to enable SDK-level debug output. When ``False``
    (the default) the SDK produces no log output of its own.

    Set ``cache_ttl`` (seconds) to enable an opt-in TTL + LRU response cache,
    keyed by flag key, type, and evaluation context. Caching is disabled by
    default; cached values may be up to ``cache_ttl`` stale.

    Set ``local_evaluation=True`` to download flag definitions once, evaluate
    flags in-process, and refresh definitions in the background. Requires
    ``account_id`` and a token with app **read** permission. Incompatible with
    ``cache_ttl``.

    Without credentials (``app_id`` + ``account_id`` and neither ``auth_token`` nor
    ``headers_factory``) the provider runs in public mode: each evaluation calls the
    app's public route, which evaluates only flags marked public. Any other flag
    resolves to the default with ``FLAG_NOT_FOUND``. Public mode has no event streams
    and no definitions route, so ``configuration_events`` is ignored and
    ``local_evaluation`` fails at ``initialize``. :attr:`change_detection` reports the
    access mode.
    """

    def __init__(
        self,
        *,
        app_id: str | None = None,
        account_id: str | None = None,
        endpoint: str | None = None,
        base_url: str = FLAGSHIP_DEFAULT_BASE_URL,
        auth_token: str | None = None,
        headers_factory: Callable[[], dict[str, str]] | None = None,
        timeout: float = 5.0,
        retries: int = 1,
        retry_delay: float = 1.0,
        logging: bool = False,
        cache_ttl: float | None = None,
        cache_max_size: int = 1000,
        local_evaluation: bool = False,
        refresh_interval: float = _DEFAULT_REFRESH_INTERVAL,
        configuration_events: bool = False,
    ) -> None:
        self._logging = logging
        self._local_evaluation = local_evaluation is True
        self._configuration_events = configuration_events is True
        self._refresh_interval = refresh_interval
        self._account_id = account_id

        if self._local_evaluation:
            if (
                not isinstance(refresh_interval, (int, float))
                or not math.isfinite(refresh_interval)
                or refresh_interval <= 0
            ):
                raise ValueError('Flagship: "refresh_interval" must be a finite number of seconds greater than 0')
            if cache_ttl is not None and cache_ttl > 0:
                raise ValueError(
                    "Flagship: local_evaluation is incompatible with cache_ttl — local evaluation has nothing to cache"
                )
            if not account_id:
                raise ValueError('Flagship: "account_id" is required when local_evaluation is enabled')
            # Fail fast if the definitions URL cannot be derived.
            resolve_definitions_endpoint(app_id=app_id, account_id=account_id, endpoint=endpoint, base_url=base_url)

        self._client = FlagshipClient(
            app_id=app_id,
            account_id=account_id,
            endpoint=endpoint,
            base_url=base_url,
            auth_token=auth_token,
            headers_factory=headers_factory,
            timeout=timeout,
            retries=retries,
            retry_delay=retry_delay,
        )
        if self._configuration_events and not self._local_evaluation and not self._client.bulk_endpoint:
            raise ValueError('Flagship: configuration events require an endpoint ending in "/evaluate"')
        self._cache: TTLCache[Hashable, FlagResolutionDetails[Any]] | None = (
            TTLCache(maxsize=cache_max_size, ttl=cache_ttl) if cache_ttl is not None and cache_ttl > 0 else None
        )
        self._cache_lock = threading.Lock()
        # Counts invalidations. An evaluation requested before one is not cached after it.
        self._cache_generation = 0

        # Local-evaluation lifecycle state.
        # Snapshot is an immutable (etag, flags) tuple swapped atomically under the GIL.
        self._snapshot: tuple[str, dict[str, Any]] | None = None
        self._stop_event = threading.Event()
        self._refresh_thread: threading.Thread | None = None
        self._event_thread: threading.Thread | None = None
        self._active_stream: httpx.Response | None = None
        self._refresh_lock = threading.RLock()
        self._remote_configuration_version: str | None = None
        self._local_configuration_version: str | None = None
        # Version announced by an event that has not been applied yet. When every attempt
        # fails with 5xx or network errors it is kept until a hinted refetch is answered
        # or a newer event replaces it; unhinted refreshes are skipped meanwhile.
        self._pending_configuration_version: str | None = None
        # The configuration version in use when that event arrived.
        self._superseded_configuration_version: str | None = None
        self._pending_thread: threading.Thread | None = None
        self._refresh_answered = True
        # Generation counter: bumped on every initialize() and shutdown() so
        # in-flight refreshes from a previous session cannot apply their result
        # after close or re-init. A boolean "closed" flag is not enough.
        self._epoch = 0
        self._lifecycle_lock = threading.Lock()
        self._stale = False

        self._access = self._client.access
        self._public = self._access == "public"
        self._stream_failures = 0
        self._status = ChangeDetectionStatus(
            access=self._access,
            mode="none",
            fallback=False,
            since=datetime.now(timezone.utc),
            reason=self._idle_reason(),
        )
        if self._public:
            # Streams need credentials, and every evaluation asks the server anyway.
            self._configuration_events = False
            _logger.info(
                "[Flagship] No credentials configured: evaluating public flags only. "
                "Pass auth_token to evaluate every flag."
            )
            if configuration_events:
                _logger.debug('[Flagship] "configuration_events" needs credentials; ignoring it')

    @property
    def change_detection(self) -> ChangeDetectionStatus:
        """The access mode and how the provider currently learns that flags changed.

        ``mode`` is ``"stream"`` while a configuration event stream is connected,
        ``"polling"`` while local definitions are refreshed on a timer only, and
        ``"none"`` otherwise: HTTP evaluation asks the server on every call. ``fallback``
        is true while the definitions timer stands in for a stream that is unavailable.
        With local evaluation, the status is ``"none"`` with the reason
        ``"not initialized"`` until ``initialize`` has loaded the definitions, and
        again after ``shutdown``.
        """
        return self._status

    def _idle_reason(self) -> str | None:
        """Why nothing refreshes in the background while no session is running."""
        if self._public:
            return _NO_CREDENTIALS
        return _NOT_INITIALIZED if self._local_evaluation else None

    def _set_status(self, mode: ChangeDetectionMode, fallback: bool, reason: str | None) -> None:
        current = self._status
        if (current.mode, current.fallback, current.reason) != (mode, fallback, reason):
            self._status = ChangeDetectionStatus(
                access=self._access, mode=mode, fallback=fallback, since=datetime.now(timezone.utc), reason=reason
            )

    def _stream_connected(self, epoch: int) -> None:
        if epoch != self._epoch:
            return
        self._stream_failures = 0
        lost = self._status.reason is not None
        self._set_status("stream", False, None)
        if lost:
            _logger.info("[Flagship] Real-time updates resumed.")

    def _stream_failed(self, epoch: int) -> None:
        """Count a failed stream attempt; the second in a row means the stream is unavailable."""
        if epoch != self._epoch:
            return
        self._stream_failures += 1
        if self._stream_failures < 2 or self._status.reason is not None:
            return
        polling = self._local_evaluation
        self._set_status("polling" if polling else "none", polling, _STREAM_UNAVAILABLE)
        _logger.warning(
            "[Flagship] Real-time updates are unavailable (%s). %s",
            _STREAM_UNAVAILABLE,
            f"Refreshing definitions every {self._refresh_interval:g} s until they resume."
            if polling
            else "Evaluations still ask the server on every call that is not cached.",
        )

    def _stream_interrupted(self, message: str) -> None:
        self._log_error("[Flagship] %s", message)
        with self._refresh_lock:
            if self._stale or self._status.fallback or not (self._local_evaluation or self._cache is not None):
                # While the definitions timer stands in for the stream, its results decide the state.
                return
            self._stale = True
            self.emit_provider_stale(ProviderEventDetails(message=message))

    def get_metadata(self) -> Metadata:
        return Metadata(name="Flagship Server Provider")

    def get_provider_hooks(self) -> list[Hook]:
        return []

    def initialize(self, evaluation_context: EvaluationContext) -> None:
        """Load definitions (local mode) and start the background refresh thread.

        Called by the OpenFeature registry. Failure raises and puts the provider
        in ``ERROR``. No-op when local evaluation is disabled.
        """
        if self._public and self._local_evaluation:
            raise GeneralError(
                "Flagship: local evaluation needs credentials, because flag definitions have no public route. "
                "Pass auth_token, or turn local_evaluation off to evaluate public flags over HTTP."
            )
        self._client._reopen()
        if not self._local_evaluation and not self._configuration_events:
            return

        # Stop any prior refresh thread before starting a new session. Bump the
        # epoch so in-flight fetches from the previous session cannot apply.
        old_thread: threading.Thread | None
        with self._lifecycle_lock:
            self._epoch += 1
            epoch = self._epoch
            self._snapshot = None
            self._stale = False
            self._remote_configuration_version = None
            self._local_configuration_version = None
            self._pending_configuration_version = None
            self._stream_failures = 0
            self._set_status("none", False, self._idle_reason())
            self._stop_event.set()
            old_thread = self._refresh_thread
            old_event_thread = self._event_thread
            old_pending_thread = self._pending_thread
            old_stream = self._active_stream
            self._refresh_thread = None
            self._event_thread = None
            self._pending_thread = None
            self._active_stream = None
            self._stop_event = threading.Event()

        if old_stream is not None:
            close_stream(old_stream)
        for old in (old_thread, old_event_thread, old_pending_thread):
            if old is not None and old.is_alive():
                old.join(timeout=_REFRESH_JOIN_TIMEOUT)

        if self._local_evaluation:
            self._fetch_and_apply_snapshot(initial=True, epoch=epoch)

        with self._lifecycle_lock:
            # Only start the refresh thread if this initialize was not superseded
            # by shutdown/re-init while the blocking fetch ran.
            if epoch == self._epoch:
                if self._local_evaluation:
                    self._set_status("polling", False, None)
                    thread = threading.Thread(
                        target=self._refresh_loop,
                        args=(epoch,),
                        name="flagship-definitions-refresh",
                        daemon=True,
                    )
                    self._refresh_thread = thread
                    thread.start()
                if self._configuration_events:
                    event_thread = threading.Thread(
                        target=self._event_loop,
                        args=(epoch, self._stop_event),
                        name="flagship-configuration-events",
                        daemon=True,
                    )
                    self._event_thread = event_thread
                    event_thread.start()

    def shutdown(self) -> None:
        self._shutdown_local()
        self._clear_cache()
        self._client.close()

    async def shutdown_async(self) -> None:
        self._shutdown_local()
        self._clear_cache()
        # Definitions and event streams use the synchronous transport.
        self._client.close()
        await self._client.aclose()

    def _shutdown_local(self) -> None:
        if not self._local_evaluation and not self._configuration_events:
            return
        with self._lifecycle_lock:
            # Bump the epoch so in-flight fetches observe a stale generation and
            # refuse to write.
            self._epoch += 1
            self._snapshot = None
            self._stale = False
            self._pending_configuration_version = None
            self._stream_failures = 0
            self._set_status("none", False, self._idle_reason())
            self._stop_event.set()
            thread = self._refresh_thread
            event_thread = self._event_thread
            pending_thread = self._pending_thread
            stream = self._active_stream
            self._refresh_thread = None
            self._event_thread = None
            self._pending_thread = None
            self._active_stream = None
        if stream is not None:
            close_stream(stream)
        current = threading.current_thread()
        for old in (thread, event_thread, pending_thread):
            if old is not None and old is not current and old.is_alive():
                old.join(timeout=_REFRESH_JOIN_TIMEOUT)

    def resolve_boolean_details(
        self,
        flag_key: str,
        default_value: bool,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[bool]:
        return self._resolve(FlagType.BOOLEAN, flag_key, default_value, evaluation_context)

    def resolve_string_details(
        self,
        flag_key: str,
        default_value: str,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[str]:
        return self._resolve(FlagType.STRING, flag_key, default_value, evaluation_context)

    def resolve_integer_details(
        self,
        flag_key: str,
        default_value: int,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[int]:
        return self._resolve(FlagType.INTEGER, flag_key, default_value, evaluation_context)

    def resolve_float_details(
        self,
        flag_key: str,
        default_value: float,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[float]:
        return self._resolve(FlagType.FLOAT, flag_key, default_value, evaluation_context)

    def resolve_object_details(
        self,
        flag_key: str,
        default_value: Sequence[FlagValueType] | Mapping[str, FlagValueType],
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[Sequence[FlagValueType] | Mapping[str, FlagValueType]]:
        return self._resolve(FlagType.OBJECT, flag_key, default_value, evaluation_context)

    async def resolve_boolean_details_async(
        self,
        flag_key: str,
        default_value: bool,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[bool]:
        return await self._resolve_async(FlagType.BOOLEAN, flag_key, default_value, evaluation_context)

    async def resolve_string_details_async(
        self,
        flag_key: str,
        default_value: str,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[str]:
        return await self._resolve_async(FlagType.STRING, flag_key, default_value, evaluation_context)

    async def resolve_integer_details_async(
        self,
        flag_key: str,
        default_value: int,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[int]:
        return await self._resolve_async(FlagType.INTEGER, flag_key, default_value, evaluation_context)

    async def resolve_float_details_async(
        self,
        flag_key: str,
        default_value: float,
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[float]:
        return await self._resolve_async(FlagType.FLOAT, flag_key, default_value, evaluation_context)

    async def resolve_object_details_async(
        self,
        flag_key: str,
        default_value: Sequence[FlagValueType] | Mapping[str, FlagValueType],
        evaluation_context: EvaluationContext | None = None,
    ) -> FlagResolutionDetails[Sequence[FlagValueType] | Mapping[str, FlagValueType]]:
        return await self._resolve_async(FlagType.OBJECT, flag_key, default_value, evaluation_context)

    def _resolve(
        self,
        flag_type: FlagType,
        flag_key: str,
        default_value: FlagValueType,
        evaluation_context: EvaluationContext | None,
    ) -> FlagResolutionDetails[Any]:
        if self._local_evaluation:
            return self._resolve_local(flag_type, flag_key, default_value, evaluation_context)

        self._log_debug("[Flagship] Evaluating flag %r", flag_key)
        key = self._cache_key(flag_type, flag_key, evaluation_context)
        generation = 0
        if key is not None:
            cached, generation = self._cache_get(key)
            if cached is not None:
                return cached
        result = self._client.evaluate(flag_key, evaluation_context)
        details = _build_details(flag_type, default_value, result)
        self._log_debug(
            "[Flagship] Flag %r resolved: value=%r reason=%s variant=%s",
            flag_key,
            details.value,
            details.reason,
            details.variant,
        )
        if key is not None and result.reason != "DISABLED":
            self._cache_store(key, details, generation)
        return details

    async def _resolve_async(
        self,
        flag_type: FlagType,
        flag_key: str,
        default_value: FlagValueType,
        evaluation_context: EvaluationContext | None,
    ) -> FlagResolutionDetails[Any]:
        if self._local_evaluation:
            # Local evaluation does no I/O — same sync path for both APIs.
            return self._resolve_local(flag_type, flag_key, default_value, evaluation_context)

        self._log_debug("[Flagship] Evaluating flag %r", flag_key)
        key = self._cache_key(flag_type, flag_key, evaluation_context)
        generation = 0
        if key is not None:
            cached, generation = self._cache_get(key)
            if cached is not None:
                return cached
        result = await self._client.evaluate_async(flag_key, evaluation_context)
        details = _build_details(flag_type, default_value, result)
        self._log_debug(
            "[Flagship] Flag %r resolved: value=%r reason=%s variant=%s",
            flag_key,
            details.value,
            details.reason,
            details.variant,
        )
        if key is not None and result.reason != "DISABLED":
            self._cache_store(key, details, generation)
        return details

    def _resolve_local(
        self,
        flag_type: FlagType,
        flag_key: str,
        default_value: FlagValueType,
        evaluation_context: EvaluationContext | None,
    ) -> FlagResolutionDetails[Any]:
        self._log_debug("[Flagship] Evaluating flag %r locally", flag_key)

        snapshot = self._snapshot
        if snapshot is None:
            msg = "Flagship local evaluation is not ready — definitions have not been loaded"
            self._log_error("[Flagship] Flag %r evaluation failed (PROVIDER_NOT_READY): %s", flag_key, msg)
            raise ProviderNotReadyError(error_message=msg)

        _etag, flags = snapshot
        flag_def = flags.get(flag_key) if isinstance(flags, dict) else None
        if not isinstance(flag_def, dict):
            msg = f'Flag "{flag_key}" was not found in local definitions'
            self._log_error("[Flagship] %s", msg)
            raise FlagNotFoundError(error_message=msg)

        try:
            normalized = normalize_context(evaluation_context)
            assert self._account_id is not None
            result = evaluate_flag(flag_def, normalized.values, self._account_id)
            response = FlagshipEvaluationResponse(
                flag_key=flag_key,
                value=result["value"],
                variant=result["variant"],
                reason=result["reason"],
                metadata=result.get("metadata", {}),
            )
            details = _build_details(flag_type, default_value, response)
            self._log_debug(
                "[Flagship] Flag %r resolved: value=%r reason=%s variant=%s",
                flag_key,
                details.value,
                details.reason,
                details.variant,
            )
            return details
        except FlagConfigError as e:
            msg = str(e)
            self._log_error("[Flagship] Flag %r evaluation failed (PARSE_ERROR): %s", flag_key, msg)
            raise ParseError(error_message=msg) from e
        except (TypeMismatchError, FlagNotFoundError, ProviderNotReadyError, ParseError):
            raise
        except Exception as e:
            # The engine is pure, so any other throw means the flag entry is malformed.
            msg = f'Flag "{flag_key}" definition is malformed: {e}'
            self._log_error("[Flagship] %s (PARSE_ERROR)", msg)
            raise ParseError(error_message=msg) from e

    def _refresh_loop(self, epoch: int) -> None:
        """Background daemon: wait ``refresh_interval``, then refresh, until stopped."""
        while not self._stop_event.wait(self._refresh_interval):
            # Re-check generation before starting the fetch so a shutdown that
            # landed during the wait is observed immediately.
            if epoch != self._epoch:
                return
            with self._refresh_lock:
                if self._pending_configuration_version is not None:
                    # An unhinted answer could predate the announced change and would end the
                    # stale state early; the hinted attempts refresh the snapshot instead.
                    continue
                self._fetch_and_apply_snapshot(initial=False, epoch=epoch)

    def _fetch_and_apply_snapshot(
        self,
        *,
        initial: bool,
        epoch: int,
        expected_version: str | None = None,
        unconditional: bool = False,
        notification: bool = False,
    ) -> bool:
        with self._refresh_lock:
            self._refresh_answered = True
            try:
                current_etag = self._snapshot[0] if self._snapshot is not None else None
                # Skip empty etag — conditional refresh is unavailable without one.
                etag = current_etag if current_etag and not unconditional else None
                result = self._client.fetch_definitions_response(etag, expected_version)
                # Stale session (closed or superseded by a newer initialize).
                if epoch != self._epoch:
                    return False

                if result is None:
                    if expected_version:
                        raise _NotPropagatedError("Configuration version has not propagated")
                    self._log_debug("[Flagship] Definitions not modified (304)")
                    if self._stale:
                        self._stale = False
                        self.emit_provider_ready(ProviderEventDetails())
                    return True

                flags, new_etag, served_version, _ = result
                version = served_version or new_etag.strip('"')
                confirmed = not expected_version or settles_change(
                    expected_version, served_version, new_etag, self._superseded_configuration_version
                )
                previous_flags = self._snapshot[1] if self._snapshot is not None else {}
                previous_version = self._local_configuration_version
                self._snapshot = (new_etag, flags)
                self._local_configuration_version = version
                if not new_etag:
                    self._log_debug(
                        "[Flagship] Definitions response had no ETag; conditional refresh (304) is unavailable"
                    )
                self._log_debug("[Flagship] Definitions snapshot updated (%d flags)", len(flags))
                if confirmed and self._stale:
                    self._stale = False
                    self.emit_provider_ready(ProviderEventDetails())
                if not initial and (new_etag != current_etag or (notification and version != previous_version)):
                    changed = sorted(
                        key for key in set(previous_flags) | set(flags) if previous_flags.get(key) != flags.get(key)
                    )
                    self.emit_provider_configuration_changed(ProviderEventDetails(flags_changed=changed or None))
                if not confirmed:
                    # Still the version in use before the event, probably from a cache that is behind.
                    raise _NotPropagatedError("Configuration version has not propagated")
                return True
            except Exception as error:
                if epoch != self._epoch:
                    return False
                if initial:
                    raise
                self._refresh_answered = _answered(error)
                if not self._stale:
                    self._stale = True
                    self.emit_provider_stale(ProviderEventDetails(message=str(error)))
                self._log_error(
                    "[Flagship] Definitions refresh failed; keeping last good snapshot: %s",
                    error,
                )
                if unconditional and isinstance(error, StreamAuthError):
                    # Retrying at once cannot help; the event loop reconnects with backoff.
                    raise
                return False

    def _refresh_remote_events(self, epoch: int, expected_version: str | None, notification: bool) -> bool:
        with self._refresh_lock:
            self._refresh_answered = True
            try:
                version, _ = self._client.fetch_bulk_version(expected_version)
                if epoch != self._epoch:
                    return False
                if expected_version and not settles_change(
                    expected_version, version, None, self._superseded_configuration_version
                ):
                    raise _NotPropagatedError("Configuration version has not propagated")
                self._clear_cache()
                if self._stale:
                    self._stale = False
                    self.emit_provider_ready(ProviderEventDetails())
                if notification and version != self._remote_configuration_version:
                    self.emit_provider_configuration_changed(ProviderEventDetails())
                self._remote_configuration_version = version
                return True
            except StreamAuthError:
                raise
            except Exception as error:
                self._refresh_answered = _answered(error)
                return False

    def _refresh_once(self, epoch: int, hint: str | None, notification: bool) -> bool:
        if self._local_evaluation:
            return self._fetch_and_apply_snapshot(
                initial=False, epoch=epoch, expected_version=hint, unconditional=True, notification=notification
            )
        return self._refresh_remote_events(epoch, hint, notification)

    def _refresh_for_event(self, epoch: int, stop: threading.Event, hint: str | None, notification: bool) -> bool:
        for delay in _EVENT_RETRY_DELAYS:
            if stop.is_set() or epoch != self._epoch:
                return False
            if self._refresh_once(epoch, hint, notification):
                return True
            if stop.wait(delay):
                return False
        return False

    def _apply_event(self, epoch: int, stop: threading.Event, hint: str | None) -> bool:
        """Refresh for a change event. Returns ``False`` when the stream should reconnect.

        When every attempt for a hinted version fails without an answer (5xx after the
        client's retries, or a network error), the hint is kept rather than dropped: the
        provider stays stale, cached evaluations are discarded, and a background retry
        keeps asking for that version until the server answers or a newer event
        replaces it. The stream stays open so that newer event can arrive.
        """
        with self._refresh_lock:
            # A newer event supersedes one that is still waiting.
            self._pending_configuration_version = hint
            self._superseded_configuration_version = (
                self._local_configuration_version if self._local_evaluation else self._remote_configuration_version
            )
        try:
            confirmed = self._refresh_for_event(epoch, stop, hint, True)
        except StreamAuthError:
            # Nothing retries this hint, and while one is set the refresh timer stands
            # still. The reconnect catches up on the change instead.
            with self._refresh_lock:
                if self._pending_configuration_version == hint:
                    self._pending_configuration_version = None
            raise
        with self._refresh_lock:
            if self._pending_configuration_version != hint or hint is None:
                return confirmed
            if confirmed or self._refresh_answered or stop.is_set() or epoch != self._epoch:
                self._pending_configuration_version = None
                return confirmed
            self._hold_pending(epoch, stop, hint)
        return True

    def _hold_pending(self, epoch: int, stop: threading.Event, hint: str) -> None:
        """Start the background retry for ``hint``. Caller holds ``_refresh_lock``."""
        # Cached evaluations predate the announced change.
        self._clear_cache()
        if (self._local_evaluation or self._cache is not None) and not self._stale:
            self._stale = True
            self.emit_provider_stale(ProviderEventDetails(message="Configuration change could not be confirmed"))
        self._log_error("[Flagship] Configuration change not confirmed by the server; retrying in the background")
        with self._lifecycle_lock:
            if stop.is_set() or epoch != self._epoch or self._pending_thread is not None:
                return
            thread = threading.Thread(
                target=self._pending_loop, args=(epoch, stop), name="flagship-pending-refetch", daemon=True
            )
            self._pending_thread = thread
            thread.start()

    def _pending_loop(self, epoch: int, stop: threading.Event) -> None:
        """Retry the pending hint until it is answered, superseded, or the provider stops."""
        while not stop.wait(_PENDING_RETRY_INTERVAL * (0.75 + random.random() * 0.5)):
            with self._refresh_lock:
                if epoch != self._epoch:
                    return
                try:
                    done = self._retry_pending(epoch)
                except StreamAuthError:
                    # Credentials were rejected; the event loop reports that on its next request.
                    self._pending_configuration_version = None
                    self._clear_cache()
                    done = True
                if done:
                    with self._lifecycle_lock:
                        if epoch == self._epoch:
                            self._pending_thread = None
                    return

    def _retry_pending(self, epoch: int) -> bool:
        """One hinted attempt for the pending hint. Returns whether nothing is pending any more.

        Caller holds ``_refresh_lock``.
        """
        hint = self._pending_configuration_version
        if hint is None:
            return True
        if self._refresh_once(epoch, hint, True):
            self._pending_configuration_version = None
            return True
        if not self._refresh_answered:
            return False
        # The server still answers with the version in use before the event: accept that.
        self._pending_configuration_version = None
        self._refresh_once(epoch, None, True)
        return True

    def _event_loop(self, epoch: int, stop: threading.Event) -> None:
        delay = _RECONNECT_DELAY
        connected = False
        while not stop.is_set() and epoch == self._epoch:
            opened_at: float | None = None
            delivered = False
            try:
                if self._local_evaluation:
                    discovery = self._client.fetch_definitions_response(request_event_stream=True)
                    if discovery is None:
                        raise GeneralError("Configuration discovery returned 304")
                    _, _, _, descriptors = discovery
                    base = self._client.definitions_endpoint or ""
                else:
                    version, descriptors = self._client.fetch_bulk_version(request_event_stream=True)
                    base = self._client.bulk_endpoint or ""
                    if not connected:
                        self._remote_configuration_version = version
                address = stream_url(descriptors, base)
                if address is None:
                    raise GeneralError("Configuration stream not available")
                timeout = httpx.Timeout(None, connect=self._client.timeout if self._client.timeout > 0 else 5.0)
                with self._client._sync_client.stream(
                    "GET", address, headers={"Accept": "text/event-stream"}, timeout=timeout, follow_redirects=False
                ) as response:
                    if response.status_code in (401, 403):
                        raise StreamAuthError("Configuration stream was not authorized")
                    if response.status_code != 200 or not response.headers.get("content-type", "").lower().startswith(
                        "text/event-stream"
                    ):
                        raise GeneralError(f"Configuration stream returned HTTP {response.status_code}")
                    with self._lifecycle_lock:
                        if stop.is_set() or epoch != self._epoch:
                            return
                        self._active_stream = response
                    with self._refresh_lock:
                        # The catch-up is unhinted, so with a hint pending it is replaced
                        # by a hinted attempt; the background retry continues if that fails.
                        caught_up = self._pending_configuration_version is not None
                        if caught_up:
                            self._retry_pending(epoch)
                    if not caught_up and not self._refresh_for_event(
                        epoch, stop, None, connected or not self._local_evaluation
                    ):
                        raise GeneralError("Configuration catch-up failed")
                    connected = True
                    opened_at = time.monotonic()
                    self._stream_connected(epoch)
                    for hint in parse_sse_lines(response.iter_lines()):
                        if stop.is_set() or epoch != self._epoch:
                            return
                        delivered = True
                        version = hint.get("etag")
                        if not self._apply_event(epoch, stop, version if isinstance(version, str) else None):
                            raise GeneralError("Configuration refresh failed")
                    raise GeneralError("Configuration stream closed")
            except StreamAuthError:
                # A refused stream says nothing certain about the API credentials (its ticket may
                # have expired), so local definitions stay in use. Definitions refreshes report theirs.
                if not stop.is_set() and epoch == self._epoch:
                    self._clear_cache()
                    self._stream_interrupted("Configuration stream authorization failed")
            except Exception:
                if not stop.is_set() and epoch == self._epoch:
                    self._stream_interrupted("Configuration stream interrupted")
            finally:
                with self._lifecycle_lock:
                    if epoch == self._epoch:
                        self._active_stream = None
            if stop.is_set() or epoch != self._epoch:
                return
            if opened_at is not None:
                # A stream that was open and dropped is not a failure; failed reconnects are.
                self._stream_failures = 0
                if delivered or time.monotonic() - opened_at >= _STABLE_STREAM_SECONDS:
                    delay = _RECONNECT_DELAY
            else:
                self._stream_failed(epoch)
            if stop.wait(delay * (0.75 + random.random() * 0.5)):
                return
            delay = min(30.0, delay * 2)

    def _cache_key(
        self,
        flag_type: FlagType,
        flag_key: str,
        evaluation_context: EvaluationContext | None,
    ) -> Hashable | None:
        if self._cache is None:
            return None
        context = normalize_context(evaluation_context).values
        serialized = json.dumps(context, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
        return (flag_key, flag_type, serialized)

    def _cache_get(self, key: Hashable) -> tuple[FlagResolutionDetails[Any] | None, int]:
        """The cached details, if any, and the cache generation to pass to :meth:`_cache_store`."""
        assert self._cache is not None
        with self._cache_lock:
            cached = self._cache.get(key)
            generation = self._cache_generation
        return (None if cached is None else replace(cached, reason=Reason.CACHED)), generation

    def _cache_store(self, key: Hashable, details: FlagResolutionDetails[Any], generation: int) -> None:
        """Cache ``details`` unless the cache was invalidated since the lookup that returned ``generation``."""
        assert self._cache is not None
        with self._cache_lock:
            if generation == self._cache_generation:
                self._cache[key] = details

    def _clear_cache(self) -> None:
        if self._cache is not None:
            with self._cache_lock:
                self._cache_generation += 1
                self._cache.clear()

    def _log_debug(self, msg: str, *args: Any) -> None:
        if self._logging:
            _logger.debug(msg, *args)

    def _log_error(self, msg: str, *args: Any) -> None:
        if self._logging:
            _logger.error(msg, *args)


def _build_details(
    flag_type: FlagType,
    default_value: Any,
    result: Any,
) -> FlagResolutionDetails[Any]:
    if result.reason == "DISABLED":
        return FlagResolutionDetails(
            value=default_value,
            reason=Reason.DISABLED,
            variant=result.variant or None,
            flag_metadata=to_flag_metadata(result.metadata),
        )

    value = _typecheck_flag_value(result.value, flag_type)

    return FlagResolutionDetails(
        value=value,
        variant=result.variant or None,
        reason=_map_reason(result.reason),
        flag_metadata=to_flag_metadata(result.metadata),
    )


def _typecheck_flag_value(value: Any, flag_type: FlagType) -> Any:
    """Validate the resolved value matches the requested flag type.

    Raises :class:`openfeature.exception.TypeMismatchError` on mismatch.
    Coerces ``int`` to ``float`` for FLOAT flags.
    """
    if flag_type == FlagType.BOOLEAN:
        if not isinstance(value, bool):
            raise TypeMismatchError(f"Expected bool, got {type(value).__name__}")
        return value

    if flag_type == FlagType.INTEGER:
        if not isinstance(value, int) or isinstance(value, bool):
            raise TypeMismatchError(f"Expected int, got {type(value).__name__}")
        return value

    if flag_type == FlagType.FLOAT:
        if isinstance(value, bool):
            raise TypeMismatchError(f"Expected float, got {type(value).__name__}")
        if isinstance(value, int):
            return float(value)
        if not isinstance(value, float):
            raise TypeMismatchError(f"Expected float, got {type(value).__name__}")
        return value

    expected = _TYPE_MAP.get(flag_type)
    if expected is None:
        raise GeneralError(f"Unknown flag type: {flag_type}")
    if not isinstance(value, expected):
        raise TypeMismatchError(f"Expected {flag_type.name.lower()}, got {type(value).__name__}")
    return value


_REASON_MAP: dict[str, Reason] = {r.value: r for r in Reason}


def _map_reason(reason: str) -> str | Reason:
    return _REASON_MAP.get(reason, reason)
