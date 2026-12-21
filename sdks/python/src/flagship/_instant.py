import re
from datetime import date

_INSTANT = re.compile(r"([+-][0-9]{6}|[0-9]{4})(-?)([0-9]{2})(-?)([0-9]{2})[Tt ]([0-9:.,]+)([Zz]|[+-][0-9:.,]+)")
_CLOCK = re.compile(r"([0-9]{2})(?:(:?)([0-9]{2})(?:(:?)([0-9]{2})(?:[.,]([0-9]{1,9}))?)?)?")
_ZONE = re.compile(
    r"\[!?(?:[+-](?:[01][0-9]|2[0-3])(?::?[0-5][0-9])?|[A-Za-z._][A-Za-z0-9._+-]*(?:/[A-Za-z0-9._+-]+)*)\]"
)
_ANNOTATION = re.compile(r"\[(!?)([a-z_][a-z0-9_-]*)=[A-Za-z0-9]+(?:-[A-Za-z0-9]+)*\]")
_MAX_EPOCH_NS = 8_640_000_000_000_000_000_000
_EPOCH_ORDINAL = date(1970, 1, 1).toordinal()


def _valid_annotations(value: str, start: int) -> bool:
    zone = _ZONE.match(value, start)
    if zone:
        start = zone.end()
    calendar: str | None = None
    while start < len(value):
        match = _ANNOTATION.match(value, start)
        if not match:
            return False
        critical, key = match.groups()
        if key == "u-ca":
            if calendar is not None and (critical or calendar):
                return False
            calendar = critical
        elif critical:
            return False
        start = match.end()
    return True


def _days_from_civil(year: int, month: int, day: int) -> int:
    # Shift expanded years into datetime's range by whole Gregorian cycles.
    cycles, year_in_cycle = divmod(year - 2000, 400)
    return cycles * 146_097 + date(2000 + year_in_cycle, month, day).toordinal() - _EPOCH_ORDINAL


def _clock_nanoseconds(value: str, *, allow_leap_second: bool) -> int | None:
    match = _CLOCK.fullmatch(value)
    if not match:
        return None
    hour_text, separator, minute_text, second_separator, second_text, fraction = match.groups()
    hour, minute, second = int(hour_text), int(minute_text or 0), int(second_text or 0)
    if (
        (second_separator is not None and separator != second_separator)
        or hour > 23
        or minute > 59
        or second > (60 if allow_leap_second else 59)
    ):
        return None
    return (hour * 3600 + minute * 60 + min(second, 59)) * 10**9 + int((fraction or "").ljust(9, "0"))


def parse_instant_millis(value: object) -> int | None:
    if not isinstance(value, str):
        return None
    match = _INSTANT.match(value)
    if not match or not _valid_annotations(value, match.end()):
        return None
    year_text, date_sep, month_text, second_date_sep, day_text, clock, zone = match.groups()
    if year_text == "-000000" or date_sep != second_date_sep:
        return None

    year, month, day = int(year_text), int(month_text), int(day_text)
    try:
        days = _days_from_civil(year, month, day)
    except ValueError:
        return None

    time = _clock_nanoseconds(clock, allow_leap_second=True)
    offset = 0 if len(zone) == 1 else _clock_nanoseconds(zone[1:], allow_leap_second=False)
    if time is None or offset is None:
        return None
    nanos = time + offset if zone.startswith("-") else time - offset
    epoch_ns = days * 86_400 * 10**9 + nanos
    return epoch_ns // 10**6 if abs(epoch_ns) <= _MAX_EPOCH_NS else None
