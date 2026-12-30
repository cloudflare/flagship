from dataclasses import dataclass, field
from datetime import datetime
from typing import Any, Literal

__all__ = ["AccessMode", "ChangeDetectionMode", "ChangeDetectionStatus", "FlagshipEvaluationResponse"]

EvaluationReason = Literal["STATIC", "TARGETING_MATCH", "DEFAULT", "DISABLED", "SPLIT"]

AccessMode = Literal["authenticated", "public", "proxied"]
ChangeDetectionMode = Literal["stream", "polling", "none"]


@dataclass
class FlagshipEvaluationResponse:
    flag_key: str
    value: Any
    variant: str
    reason: EvaluationReason
    metadata: dict[str, Any] = field(default_factory=dict)


@dataclass(frozen=True)
class ChangeDetectionStatus:
    """How a provider currently learns that flags changed.

    ``access`` is fixed at construction: ``"authenticated"`` (every flag), ``"public"``
    (no credentials sent, public flags only) or ``"proxied"`` (a custom URL, treated as
    authenticated). ``mode`` is ``"stream"``, ``"polling"`` or ``"none"``. ``fallback``
    is true while polling stands in for a stream, with ``reason`` saying why. ``since``
    is when ``mode``, ``fallback`` or ``reason`` last changed (UTC).
    """

    access: AccessMode
    mode: ChangeDetectionMode
    fallback: bool
    since: datetime
    reason: str | None = None
