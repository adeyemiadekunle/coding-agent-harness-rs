import unittest
from datetime import datetime, timedelta

from booking import Calendar, Conflict, Interval, Rule, occurrences


def span(month, day, start, end, year=2025):
    return Interval(datetime(year, month, day, start), datetime(year, month, day, end))


HOUR = timedelta(hours=1)


class HiddenTest(unittest.TestCase):
    def test_interval_must_be_positive(self):
        for end in (9, 8):
            with self.assertRaises(ValueError):
                span(1, 1, 9, end)

    def test_monthly_returns_to_the_original_day(self):
        found = [i.start.date().isoformat() for i in occurrences(span(1, 31, 9, 10), Rule("monthly", 5))]
        self.assertEqual(found, ["2025-01-31", "2025-02-28", "2025-03-31", "2025-04-30", "2025-05-31"])
        found = [i.start.date().isoformat() for i in occurrences(span(11, 30, 9, 10, 2023), Rule("monthly", 3, 3))]
        self.assertEqual(found, ["2023-11-30", "2024-02-29", "2024-05-30"])

    def test_monthly_keeps_the_length_over_midnight(self):
        first = Interval(datetime(2025, 1, 31, 23), datetime(2025, 2, 1, 1))
        second = list(occurrences(first, Rule("monthly", 2)))[1]
        self.assertEqual(second, Interval(datetime(2025, 2, 28, 23), datetime(2025, 3, 1, 1)))

    def test_every(self):
        found = [i.start.day for i in occurrences(span(1, 1, 9, 10), Rule("daily", 3, 2))]
        self.assertEqual(found, [1, 3, 5])
        found = [i.start.day for i in occurrences(span(1, 1, 9, 10), Rule("weekly", 3, 2))]
        self.assertEqual(found, [1, 15, 29])

    def test_bad_rules(self):
        for rule in (Rule("yearly", 2), Rule("daily", 0), Rule("daily", 2, 0)):
            with self.assertRaises(ValueError):
                list(occurrences(span(1, 1, 9, 10), rule))
            calendar = Calendar()
            with self.assertRaises(ValueError):
                calendar.book(span(1, 1, 9, 10), "x", rule)
            self.assertEqual(calendar.bookings(), [])

    def test_a_series_is_booked_completely_or_not_at_all(self):
        calendar = Calendar()
        calendar.book(span(1, 3, 9, 10), "blocker")
        before = list(calendar.bookings())
        with self.assertRaises(Conflict):
            calendar.book(span(1, 1, 9, 10), "series", Rule("daily", 5))
        self.assertEqual(calendar.bookings(), before)

    def test_a_series_can_conflict_with_itself(self):
        calendar = Calendar()
        long = Interval(datetime(2025, 1, 1, 9), datetime(2025, 1, 2, 10))
        with self.assertRaises(Conflict):
            calendar.book(long, "long", Rule("daily", 2))
        self.assertEqual(calendar.bookings(), [])

    def test_cancel_one_occurrence(self):
        calendar = Calendar()
        series = calendar.book(span(1, 1, 9, 10), "s", Rule("daily", 3))
        other = calendar.book(span(1, 2, 11, 12), "o")
        calendar.cancel(series, start=datetime(2025, 1, 2, 9))
        self.assertEqual([(i.start.day, b) for i, _, b in calendar.bookings()], [(1, series), (2, other), (3, series)])
        with self.assertRaises(KeyError):
            calendar.cancel(series, start=datetime(2025, 1, 2, 9))
        with self.assertRaises(KeyError):
            calendar.cancel(other, start=datetime(2025, 1, 1, 9))
        calendar.cancel(series)
        self.assertEqual(len(calendar.bookings()), 1)
        with self.assertRaises(KeyError):
            calendar.cancel(series)

    def test_bookings_are_ordered_and_safe_to_change(self):
        calendar = Calendar()
        calendar.book(span(1, 5, 9, 10), "late")
        calendar.book(span(1, 1, 9, 10), "early")
        listed = calendar.bookings()
        self.assertEqual([title for _, title, _ in listed], ["early", "late"])
        listed.clear()
        self.assertEqual(len(calendar.bookings()), 2)

    def test_free_slots_at_the_edges(self):
        calendar = Calendar()
        window = span(1, 1, 9, 17)
        self.assertEqual(calendar.free_slots(window, HOUR), [window])
        calendar.book(span(1, 1, 16, 18), "over the end")
        calendar.book(span(1, 1, 8, 10), "over the start")
        calendar.book(span(1, 1, 20, 21), "after")
        calendar.book(span(1, 1, 6, 7), "before")
        calendar.book(span(1, 1, 11, 12), "middle")
        self.assertEqual(calendar.free_slots(window, HOUR), [span(1, 1, 10, 11), span(1, 1, 12, 16)])
        self.assertEqual(calendar.free_slots(window, 2 * HOUR), [span(1, 1, 12, 16)])
        self.assertEqual(calendar.free_slots(span(1, 1, 8, 9), timedelta(minutes=1)), [])
