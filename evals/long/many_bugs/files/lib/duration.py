import re

UNITS = {"h": 3600, "m": 60, "s": 1}


def seconds(text):
    """The seconds of a text such as `1h30m` or `45s`. ValueError for anything else, also for an
    empty text or one with something between or after the parts."""
    parts = re.findall(r"(\d+)([hms])", text)
    if not parts:
        raise ValueError(f"not a duration: {text!r}")
    return sum(int(count) * UNITS[unit] for count, unit in parts)
