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
    current = first
    for _ in range(rule.count):
        yield current
        if rule.frequency == "daily":
            step = timedelta(days=1)
        elif rule.frequency == "weekly":
            step = timedelta(days=7)
        else:
            step = timedelta(days=30)
        current = Interval(current.start + step, current.end + step)
