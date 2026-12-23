from .interval import Interval
from .recurrence import occurrences


class Conflict(Exception):
    pass


class Calendar:
    def __init__(self):
        self._bookings = []
        self._next_id = 1

    def book(self, interval, title, rule=None):
        items = list(occurrences(interval, rule)) if rule else [interval]
        added = []
        for item in items:
            for other, other_title, _ in self._bookings + added:
                if item.overlaps(other):
                    raise Conflict(f"{title} conflicts with {other_title}")
            added.append((item, title, self._next_id))
        self._bookings = sorted(self._bookings + added, key=lambda b: b[0])
        self._next_id += 1
        return added[0][2]

    def bookings(self):
        return list(self._bookings)

    def cancel(self, booking_id, start=None):
        kept = [
            b
            for b in self._bookings
            if b[2] != booking_id or (start is not None and b[0].start != start)
        ]
        if len(kept) == len(self._bookings):
            raise KeyError(booking_id)
        self._bookings = kept

    def free_slots(self, window, minimum):
        slots = []
        cursor = window.start
        for interval, _, _ in self._bookings:
            if not interval.overlaps(window):
                continue
            if interval.start > cursor and interval.start - cursor >= minimum:
                slots.append(Interval(cursor, interval.start))
            cursor = max(cursor, interval.end)
        if window.end > cursor and window.end - cursor >= minimum:
            slots.append(Interval(cursor, window.end))
        return slots
