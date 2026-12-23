from .interval import Interval
from .recurrence import occurrences


class Conflict(Exception):
    pass


class Calendar:
    def __init__(self):
        self._bookings = []
        self._next_id = 1

    def book(self, interval, title, rule=None):
        booking_id = self._next_id
        self._next_id += 1
        for item in occurrences(interval, rule) if rule else [interval]:
            for other, other_title, _ in self._bookings:
                if item.overlaps(other):
                    raise Conflict(f"{title} conflicts with {other_title}")
            self._bookings.append((item, title, booking_id))
        return booking_id

    def bookings(self):
        return self._bookings

    def cancel(self, booking_id, start=None):
        raise NotImplementedError

    def free_slots(self, window, minimum):
        slots = []
        cursor = window.start
        for interval, _, _ in self._bookings:
            if interval.start - cursor >= minimum:
                slots.append(Interval(cursor, interval.start))
            cursor = interval.end
        return slots
