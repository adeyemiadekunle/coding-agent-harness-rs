import unittest
from datetime import datetime, timedelta

from booking import Calendar, Conflict, Interval, Rule


def at(day, hour, minute=0, month=1):
    return datetime(2025, month, day, hour, minute)


def meeting(day, start, end, month=1):
    return Interval(at(day, start, month=month), at(day, end, month=month))


class BookingTest(unittest.TestCase):
    def test_overlapping_meetings_conflict(self):
        calendar = Calendar()
        calendar.book(meeting(1, 9, 11), "a")
        with self.assertRaises(Conflict):
            calendar.book(meeting(1, 10, 12), "b")

    def test_touching_meetings_do_not_conflict(self):
        calendar = Calendar()
        calendar.book(meeting(1, 9, 10), "a")
        calendar.book(meeting(1, 10, 11), "b")
        self.assertEqual(len(calendar.bookings()), 2)

    def test_free_slots(self):
        calendar = Calendar()
        calendar.book(meeting(1, 10, 11), "a")
        slots = calendar.free_slots(meeting(1, 9, 12), timedelta(minutes=30))
        self.assertEqual(slots, [meeting(1, 9, 10), meeting(1, 11, 12)])

    def test_cancel_a_booking(self):
        calendar = Calendar()
        booking = calendar.book(meeting(1, 9, 10), "a", Rule("daily", 3))
        calendar.cancel(booking)
        self.assertEqual(calendar.bookings(), [])


if __name__ == "__main__":
    unittest.main()
