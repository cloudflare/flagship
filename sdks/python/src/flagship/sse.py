import json
import socket
from collections.abc import Iterable, Iterator
from datetime import datetime
from urllib.parse import urljoin, urlparse

import httpx
from openfeature.exception import GeneralError


class StreamAuthError(GeneralError):
    """A request was rejected with ``401`` or ``403``."""

    def __init__(self, message: str, status: int | None = None) -> None:
        super().__init__(message)
        self.args = (message,)
        self.status = status


def stream_url(descriptors: list[dict[str, object]], base: str) -> str | None:
    urls = stream_urls(descriptors, base)
    return urls[0] if urls else None


def stream_urls(descriptors: list[dict[str, object]], base: str) -> list[str]:
    """Resolve every usable ``sse`` descriptor, ignoring unknown types and unsafe URLs."""
    urls: list[str] = []
    for descriptor in descriptors:
        if descriptor.get("type") != "sse":
            continue
        raw = descriptor.get("url")
        origin = base
        if not isinstance(raw, str):
            endpoint = descriptor.get("endpoint")
            if not isinstance(endpoint, dict):
                continue
            raw = endpoint.get("requestUri")
            candidate = endpoint.get("origin")
            if isinstance(candidate, str):
                origin = candidate
        if not isinstance(raw, str) or not raw:
            continue
        address = urljoin(origin, raw)
        parsed = urlparse(address)
        if (
            parsed.username
            or parsed.password
            or parsed.fragment
            or not parsed.hostname
            or (
                parsed.scheme != "https"
                and not (parsed.scheme == "http" and parsed.hostname in ("localhost", "127.0.0.1"))
            )
        ):
            continue
        if address not in urls:
            urls.append(address)
    return urls


def inactivity_delay(descriptors: list[dict[str, object]]) -> float | None:
    """The first valid ``inactivityDelaySec`` advertised by a descriptor, in seconds."""
    for descriptor in descriptors:
        value = descriptor.get("inactivityDelaySec")
        if isinstance(value, int) and not isinstance(value, bool) and value >= 1:
            return float(value)
    return None


def last_modified(value: object) -> int | str | None:
    """Validate ``lastModified``: Unix seconds or an ISO 8601 date-time, per OFREP."""
    if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
        return value
    if isinstance(value, str) and 0 < len(value) <= 256:
        try:
            datetime.fromisoformat(value.replace("Z", "+00:00"))
        except ValueError:
            return None
        return value
    return None


def settles_change(
    pending_configuration_version: str,
    configuration_version: str | None,
    response_etag: str | None,
    applied_configuration_version: str | None = None,
) -> bool:
    """Whether a successful response to a request for an announced change settles that change.

    Three identifiers are involved, and all are opaque:

    - ``pending_configuration_version``: the ``etag`` of the change event, which the request
      carried as ``flagConfigEtag``. It names the configuration that was announced.
    - ``configuration_version``: the response's ``metadata.version``. It names the configuration
      that was served, and ``applied_configuration_version`` the one that was in use when the
      event arrived.
    - ``response_etag``: the response's HTTP ``ETag``. It validates this response in
      ``If-None-Match``. A generic OFREP server may also use it as the event's ``etag``.

    A response settles the change when it serves the announced version, or a version other than
    the one in use before: a newer change can replace the announced one before it is fetched.
    A response that still serves the version in use can come from a cache that is behind.
    ``metadata.version`` is optional in OFREP, so a response without one is accepted.
    """
    if not configuration_version:
        return True
    wanted = _bare_etag(pending_configuration_version)
    if configuration_version in (pending_configuration_version, wanted):
        return True
    if response_etag and _bare_etag(response_etag) == wanted:
        return True
    return applied_configuration_version is not None and configuration_version != applied_configuration_version


def _bare_etag(value: str) -> str:
    return value.removeprefix("W/").strip('"')


def close_stream(response: httpx.Response) -> None:
    """Close a streaming response that another thread may be blocked reading.

    Closing a socket does not wake a ``recv()`` that is already blocked on every
    platform, but shutting the connection down does.
    """
    try:
        sock = response.extensions["network_stream"].get_extra_info("socket")
        if isinstance(sock, socket.socket):
            # Not ``sock.shutdown()``: on a TLS socket that also drops the TLS state the reader is using.
            socket.socket.shutdown(sock, socket.SHUT_RDWR)
    except Exception:
        pass
    try:
        response.close()
    except Exception:
        pass


def parse_sse_lines(lines: Iterable[str]) -> Iterator[dict[str, object]]:
    data: list[str] = []
    event_type = ""
    size = 0
    for line in lines:
        line = line.rstrip("\r\n")
        if not line:
            if data and event_type in ("", "message"):
                try:
                    message = json.loads("\n".join(data))
                except (ValueError, TypeError):
                    message = None
                if (
                    isinstance(message, dict)
                    and message.get("type") == "refetchEvaluation"
                    and ("etag" not in message or (isinstance(message["etag"], str) and len(message["etag"]) <= 256))
                ):
                    yield message
            data = []
            event_type = ""
            size = 0
        elif line.startswith("data:"):
            size += len(line)
            if size > 65536:
                raise ValueError("Configuration event too large")
            data.append(line[5:].removeprefix(" "))
        elif line.startswith("event:"):
            event_type = line[6:].strip()
