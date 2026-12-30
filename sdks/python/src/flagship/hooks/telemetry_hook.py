import logging
import time
import weakref
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from typing import TYPE_CHECKING, Any, Literal

from openfeature.hook import Hook

if TYPE_CHECKING:
    from openfeature.exception import ErrorCode
    from openfeature.flag_evaluation import FlagEvaluationDetails, FlagValueType
    from openfeature.hook import HookContext, HookHints

__all__ = ["TelemetryEvent", "TelemetryHook"]

_logger = logging.getLogger("flagship")
_lookup_warned = False


@dataclass
class TelemetryEvent:
    type: Literal["evaluation", "error"]
    flag_key: str
    timestamp: int
    duration_ms: float | None = None
    value: Any = None
    reason: str | None = None
    variant: str | None = None
    error_code: "ErrorCode | None" = None
    error_message: str | None = None
    context: Any = None
    hints: Mapping[str, Any] | None = None
    # From the provider's ``change_detection`` status, when it reports one:
    # "authenticated", "public" or "proxied", and "stream", "polling" or "none".
    access: str | None = None
    change_detection_mode: str | None = None


class TelemetryHook(Hook):
    """Emits a :class:`TelemetryEvent` for every flag evaluation.

    Useful for sending evaluation metrics to an analytics service::

        api.add_hooks([TelemetryHook(analytics.track)])

    Each event records the access mode and change-detection mode of the provider that
    served the evaluation, so you can graph how often clients run in public mode or
    in a polling fallback. The provider is the one registered for the evaluating
    client's domain; pass ``provider`` to name it explicitly.
    """

    def __init__(self, on_event: Callable[[TelemetryEvent], None], provider: Any = None) -> None:
        self._on_event = on_event
        self._provider = provider
        self._start_times: weakref.WeakKeyDictionary[Any, float] = weakref.WeakKeyDictionary()
        self._hints: weakref.WeakKeyDictionary[Any, Any] = weakref.WeakKeyDictionary()

    def before(self, hook_context: "HookContext", hints: "HookHints") -> None:
        self._start_times[hook_context] = time.monotonic()
        if hints:
            self._hints[hook_context] = hints

    def after(
        self,
        hook_context: "HookContext",
        details: "FlagEvaluationDetails[FlagValueType]",
        hints: "HookHints",
    ) -> None:
        access, mode = self._change_detection(hook_context)
        self._on_event(
            TelemetryEvent(
                type="evaluation",
                flag_key=hook_context.flag_key,
                timestamp=_now_ms(),
                duration_ms=self._pop_duration(hook_context),
                value=details.value,
                reason=str(details.reason) if details.reason is not None else None,
                variant=details.variant,
                error_code=details.error_code,
                error_message=details.error_message,
                context=hook_context.evaluation_context,
                hints=self._hints.get(hook_context),
                access=access,
                change_detection_mode=mode,
            )
        )

    def error(
        self,
        hook_context: "HookContext",
        exception: Exception,
        hints: "HookHints",
    ) -> None:
        access, mode = self._change_detection(hook_context)
        self._on_event(
            TelemetryEvent(
                type="error",
                flag_key=hook_context.flag_key,
                timestamp=_now_ms(),
                duration_ms=self._pop_duration(hook_context),
                error_message=str(exception),
                context=hook_context.evaluation_context,
                hints=self._hints.get(hook_context),
                access=access,
                change_detection_mode=mode,
            )
        )

    def finally_after(
        self,
        hook_context: "HookContext",
        details: "FlagEvaluationDetails[FlagValueType]",
        hints: "HookHints",
    ) -> None:
        self._start_times.pop(hook_context, None)
        self._hints.pop(hook_context, None)

    def _change_detection(self, hook_context: "HookContext") -> tuple[str | None, str | None]:
        provider = self._provider if self._provider is not None else _provider_for(hook_context)
        status = getattr(provider, "change_detection", None)
        access = getattr(status, "access", None)
        mode = getattr(status, "mode", None)
        return (access if isinstance(access, str) else None, mode if isinstance(mode, str) else None)

    def _pop_duration(self, hook_context: "HookContext") -> float | None:
        start = self._start_times.pop(hook_context, None)
        return None if start is None else (time.monotonic() - start) * 1000.0


def _provider_for(hook_context: "HookContext") -> Any:
    """The provider registered for the evaluating client's domain, if it can be found."""
    global _lookup_warned
    try:
        from openfeature import api

        metadata = getattr(hook_context, "client_metadata", None)
        return api.get_client(getattr(metadata, "domain", None)).provider
    except Exception:
        if not _lookup_warned:
            _lookup_warned = True
            _logger.warning(
                "[Flagship] TelemetryHook could not look up the provider for an evaluation, so events do not "
                "record access or change_detection_mode. Pass provider= to TelemetryHook to name it."
            )
        return None


def _now_ms() -> int:
    return int(time.time() * 1000)
