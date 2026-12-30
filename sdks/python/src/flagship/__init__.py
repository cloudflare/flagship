from importlib.metadata import version

from ._types import ChangeDetectionStatus, FlagshipEvaluationResponse
from .client import FLAGSHIP_DEFAULT_BASE_URL, FlagshipClient
from .client_provider import FlagshipClientProvider
from .context import context_to_query_params
from .hooks import LoggingHook, TelemetryEvent, TelemetryHook
from .provider import FlagshipServerProvider

__version__ = version("cloudflare-flagship")

__all__ = [
    "__version__",
    "ChangeDetectionStatus",
    "FLAGSHIP_DEFAULT_BASE_URL",
    "FlagshipClient",
    "FlagshipClientProvider",
    "FlagshipEvaluationResponse",
    "FlagshipServerProvider",
    "LoggingHook",
    "TelemetryEvent",
    "TelemetryHook",
    "context_to_query_params",
]
