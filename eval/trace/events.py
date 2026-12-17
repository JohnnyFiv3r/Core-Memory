"""A SourceEvent read as `core-memory ingest` reads one, and the text the
store would hold of it. explore.py searches that text, so it has to be the
store's to the byte, and an event ingest would refuse must not be searched.

This follows `core-memory-contract` (event.rs, json.rs, timestamp.rs) and the content
rules of `core-memory-core` (content.rs). What depends on the config is not
checked: whether the profile exists, which content it takes and how large an
event may be.
"""

import calendar
import datetime
import decimal
import json
import re
import unicodedata

MAX_DEPTH = 64
MAX_EXACT_INTEGER = 1 << 53
# The name serde_json uses to mark a raw value inside itself.
RAW_VALUE = "$serde_json::private::RawValue"
PRECISIONS = ("instant", "second", "minute", "hour", "day", "month", "year", "interval", "unknown")


class Refused(ValueError):
    """Why a line is not an event. It names fields and never repeats text."""


def refuse(field, problem):
    raise Refused(f"{field} {problem}")


def parse(line):
    """The JSON of a line, refused where two readers could read it two ways."""

    def unique(pairs):
        value = dict(pairs)
        if len(value) != len(pairs):
            refuse("an object", "has a key twice")
        return value

    def constant(_):
        refuse("a number", "is not JSON")

    try:
        value = json.loads(line, object_pairs_hook=unique, parse_constant=constant)
    except json.JSONDecodeError:
        raise Refused("not JSON") from None
    except RecursionError:
        raise Refused(f"nested more than {MAX_DEPTH} levels deep") from None
    check_values(value, 0)
    return value


def check_values(value, inside):
    """Nesting, strings that are not Unicode text, and objects that hold
    serde_json's mark for a raw value as a key, at any depth and in any
    position, the event's own object included: ingest refuses them, because
    PostgreSQL stores an object's keys in length order and the mark, where
    it stands first, is read as serde_json's own."""
    if isinstance(value, str):
        if any("\ud800" <= c <= "\udfff" for c in value):
            refuse("a string", "holds half of a surrogate pair")
        return
    if not isinstance(value, (dict, list)):
        return
    if inside == MAX_DEPTH:
        raise Refused(f"nested more than {MAX_DEPTH} levels deep")
    if isinstance(value, dict) and RAW_VALUE in value:
        refuse("an object", "holds a reserved name of serde_json as a key")
    for item in [*value, *value.values()] if isinstance(value, dict) else value:
        check_values(item, inside + 1)


def check_exact(value, field):
    """Numbers canonical JSON would round are refused."""
    if isinstance(value, dict):
        value = list(value.values())
    if isinstance(value, list):
        for item in value:
            check_exact(item, field)
    elif isinstance(value, (int, float)) and not isinstance(value, bool):
        whole = isinstance(value, int) or value.is_integer()
        if value in (float("inf"), float("-inf")) or (whole and abs(value) > MAX_EXACT_INTEGER):
            refuse(field, "holds a number that cannot be represented exactly")


def number(value):
    """A number as RFC 8785 writes it: as JavaScript prints a double."""
    value = float(value)
    if value == 0:
        return "0"
    sign = "-" if value < 0 else ""
    parts = decimal.Decimal(repr(abs(value))).as_tuple()
    digits = "".join(map(str, parts.digits))
    point = len(digits) + parts.exponent
    digits = digits.rstrip("0")
    if len(digits) <= point <= 21:
        return sign + digits + "0" * (point - len(digits))
    if 0 < point <= 21:
        return sign + digits[:point] + "." + digits[point:]
    if -6 < point <= 0:
        return sign + "0." + "0" * -point + digits
    mantissa = digits[0] + ("." + digits[1:] if len(digits) > 1 else "")
    return f"{sign}{mantissa}e{point - 1:+d}"


def canonical(value):
    """A JSON value in RFC 8785 canonical form."""
    if isinstance(value, dict):
        # Keys are ordered by their UTF-16 code units.
        keys = sorted(value, key=lambda k: k.encode("utf-16-be"))
        return "{" + ",".join(f"{canonical(k)}:{canonical(value[k])}" for k in keys) + "}"
    if isinstance(value, list):
        return "[" + ",".join(map(canonical, value)) + "]"
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return number(value)
    return json.dumps(value, ensure_ascii=False)


# What each field must be. A check takes the value and the field's name.

def string(value, field):
    if not isinstance(value, str):
        refuse(field, "must be a string")


def identifier(value, field, most=512):
    string(value, field)
    if not value or len(value.encode()) > most or any(unicodedata.category(c) == "Cc" for c in value):
        refuse(field, f"must be 1 to {most} bytes with no control characters")


def boolean(value, field):
    if not isinstance(value, bool):
        refuse(field, "must be true or false")


def whole(low, high):
    def check(value, field):
        if not isinstance(value, int) or isinstance(value, bool) or not low <= value <= high:
            refuse(field, f"must be a whole number from {low} to {high}")

    return check


# The engine takes any one ASCII character between the date and the time.
RFC3339 = re.compile(
    r"(\d{4})-(\d\d)-(\d\d)[\x00-\x7f](\d\d):(\d\d):(\d\d)(?:\.(\d+))?(?:[Zz]|([+-])(\d\d):(\d\d))", re.ASCII
)


def instant(value, field="timestamp"):
    """An RFC 3339 time, as seconds and a fraction that order as instants."""
    string(value, field)
    m = RFC3339.fullmatch(value)
    if m:
        year, month, day, hour, minute, second = map(int, m.groups()[:6])
        ahead, behind = int(m[9] or 0), int(m[10] or 0)
        fraction = (m[7] or "").ljust(9, "0")[:9]
        # A leap second is taken as the nanosecond before it.
        leap = second == 60
        if leap:
            second, fraction = 59, "999999999"
        if (1 <= month <= 12 and 1 <= day <= calendar.monthrange(year or 4, month)[1] and hour < 24
                and minute < 60 and second < 60 and ahead < 24 and behind < 60):
            days = datetime.date(year or 400, month, day).toordinal() - (0 if year else 146097)
            offset = (ahead * 3600 + behind * 60) * (-1 if m[8] == "-" else 1)
            seconds = days * 86400 + hour * 3600 + minute * 60 + second - offset
            # It can only end a month in UTC. The calendar repeats every
            # 146097 days, which keeps the day after in Python's range.
            if leap and not (seconds % 86400 == 86399
                             and datetime.date.fromordinal(seconds // 86400 % 146097 + 1).day == 1):
                refuse(field, "must be an RFC 3339 timestamp")
            # In UTC the instant has to fall in years 0000 to 9999.
            if not -365 * 86400 <= seconds < (datetime.date.max.toordinal() + 1) * 86400:
                refuse(field, "falls outside years 0000 to 9999")
            return seconds, fraction
    refuse(field, "must be an RFC 3339 timestamp")


def one_of(allowed):
    def check(value, field):
        if value not in allowed:
            refuse(field, "must be one of " + ", ".join(allowed))

    return check


def items(check_item, most=None):
    def check(value, field):
        if not isinstance(value, list) or (most is not None and len(value) > most):
            refuse(field, "must be a list" + (f" of at most {most}" if most else ""))
        for item in value:
            check_item(item, field)

    return check


def strings_by_key(most=None):
    def check(value, field):
        if not isinstance(value, dict) or (most is not None and len(value) > most):
            refuse(field, "must be an object" + (f" of at most {most} entries" if most else ""))
        for item in value.values():
            string(item, field)

    return check


def shape(required, optional=(), defaulted=()):
    """An object with no field but these. A field of `optional` may also be
    null; one of `defaulted` may be left out and may not be null."""
    required, optional, defaulted = dict(required), dict(optional), dict(defaulted)
    known = {**required, **optional, **defaulted}

    def check(value, field):
        if not isinstance(value, dict):
            refuse(field, "must be an object")
        for name in required:
            if name not in value:
                refuse(f"{field}.{name}", "is missing")
        for name, item in value.items():
            if name not in known:
                refuse(field, "has a field the contract does not know")
            if not (item is None and name in optional):
                known[name](item, f"{field}.{name}")

    return check


ACTOR = shape({"id": identifier, "kind": identifier}, {"role": identifier})
OCCURRED = shape(
    {"precision": one_of(PRECISIONS)},
    {"at": instant, "end": instant, "raw": identifier, "timezone": identifier},
)
REF = shape({"external_id": identifier}, {"source_ns": identifier, "revision": identifier})
CORRELATION = shape({k: identifier for k in ("source_system", "object_type", "key_kind", "value")})
RECORD = shape(
    {k: identifier for k in ("system", "object_type", "object_key", "action")},
    {"effective_at": instant},
    {"changed_fields": strings_by_key(64)},
)
DOCUMENT = shape({}, {"title": string, "page": whole(1, 2**32 - 1)}, {"section_path": items(string, 256)})
STRUCTURE = shape(
    {},
    {"thread": identifier, "session": identifier, "parent": REF, "reply_to": REF, "revision_of": REF,
     "record": RECORD, "document": DOCUMENT},
    {"references": items(REF, 256), "correlation_keys": items(CORRELATION, 256)},
)


def digest(value, field):
    if not isinstance(value, str) or not re.fullmatch("[0-9a-f]{64}", value):
        refuse(field, "must be 64 lowercase hex characters")


CHECKPOINT = shape({
    "key": lambda value, field: identifier(value, field, 128),
    "expected_sequence": whole(0, 2**64 - 1),
    "next_sequence": whole(1, 2**63 - 1),
    "hash": digest,
})
TOOL_CALL = shape({"tool": identifier, "input": lambda value, field: check_exact(value, field), "output": string},
                  {"is_error": boolean})

REQUIRED = ("scope", "source_ns", "external_id", "profile_id", "media_type", "parser_contract_version")
OPTIONAL = {"revision": identifier, "occurred_at": OCCURRED, "actor": ACTOR, "checkpoint": CHECKPOINT}
DEFAULTED = {"structure": STRUCTURE, "attributes": strings_by_key(64)}


def stored_text(content):
    """The content as the store holds it."""
    kind = next(iter(content)) if isinstance(content, dict) and len(content) == 1 else None
    if kind == "text":
        string(content["text"], "content.text")
        said = content["text"]
        if not said.strip():
            refuse("content", "is empty or only whitespace")
    elif kind == "json":
        check_exact(content["json"], "content.json")
        said = canonical(content["json"])
    elif kind == "tool_call":
        call = content["tool_call"]
        TOOL_CALL(call, "content.tool_call")
        said = canonical(call["input"]) + "\n" + call["output"]
    else:
        refuse("content", "must be one of text, json or tool_call")
    if "\0" in said:
        refuse("content", "holds U+0000, which cannot be stored")
    return said


def read(line):
    """The event of one line and the text the store would hold of it. Raises
    Refused where ingest would not take it."""
    event = parse(line)
    if not isinstance(event, dict):
        raise Refused("not an object")
    for name in (*REQUIRED, "content"):
        if name not in event:
            refuse(name, "is missing")
    for name in REQUIRED:
        identifier(event[name], name)
    for name, value in event.items():
        if name in OPTIONAL and value is not None:
            OPTIONAL[name](value, name)
        elif name in DEFAULTED:
            DEFAULTED[name](value, name)
        elif name not in (*REQUIRED, *OPTIONAL, "content"):
            # A field the contract does not know is kept, and hashed.
            check_exact(value, name)

    occurred = event.get("occurred_at")
    if occurred:
        at, end = occurred.get("at"), occurred.get("end")
        if end is not None and (at is None or instant(end) < instant(at)):
            refuse("occurred_at.end", "needs an `at` it does not precede")
        if occurred["precision"] != "unknown" and at is None and occurred.get("raw") is None:
            refuse("occurred_at", "needs `at` or `raw` for a known precision")
    for key, value in (event.get("attributes") or {}).items():
        if not re.fullmatch("[a-z][a-z0-9_]{0,63}", key) or len(value.encode()) > 512:
            refuse("attributes", "have keys like `a_key` and values of at most 512 bytes")
    mark = event.get("checkpoint")
    if mark and mark["next_sequence"] <= mark["expected_sequence"]:
        refuse("checkpoint.next_sequence", "must be greater than expected_sequence")
    return event, stored_text(event["content"])
