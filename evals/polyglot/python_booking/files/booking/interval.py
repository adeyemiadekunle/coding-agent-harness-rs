from dataclasses import dataclass
from datetime import datetime, timedelta


@dataclass(frozen=True, order=True)
class Interval:
    start: datetime
    end: datetime

    def overlaps(self, other):
        return self.start <= other.end and other.start <= self.end

    @property
    def length(self) -> timedelta:
        return self.end - self.start
