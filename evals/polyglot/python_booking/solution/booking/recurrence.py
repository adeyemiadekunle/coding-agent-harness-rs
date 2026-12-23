from calendar import monthrange
from dataclasses import dataclass
from datetime import timedelta

from .interval import Interval


@dataclass(frozen=True)
class Rule:
    frequency: str
    count: int
    every: int = 1


def occurrences(first, rule):
    """Yields the interval of every occurrence, starting with `first`."""
    if rule.frequency not in ("daily", "weekly", "monthly"):
        raise ValueError(f"unknown frequency {rule.frequency!r}")
    if rule.count < 1 or rule.every < 1:
        raise ValueError("count and every must be at least 1")
    for index in range(rule.count):
        periods = index * rule.every
        if rule.frequency == "monthly":
            months = first.start.month - 1 + periods
            year, month = first.start.year + months // 12, months % 12 + 1
            day = min(first.start.day, monthrange(year, month)[1])
            start = first.start.replace(year=year, month=month, day=day)
        else:
            days = 1 if rule.frequency == "daily" else 7
            start = first.start + timedelta(days=days * periods)
        yield Interval(start, start + first.length)
