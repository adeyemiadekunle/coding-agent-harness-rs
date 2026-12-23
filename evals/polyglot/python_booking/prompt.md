The `booking` package manages one meeting room. It has bugs and missing features. Make it follow these rules:

1. A meeting includes its start and excludes its end, so meetings that only touch do not conflict.
2. `Interval` rejects an end that is not after its start with `ValueError`.
3. `Calendar.book` returns the id of the new booking. With a `Rule`, every occurrence belongs to that one booking. If any occurrence conflicts, with another booking or with another occurrence of its own, `book` raises `Conflict` and books nothing.
4. `occurrences` supports the frequencies `daily`, `weekly` and `monthly`, repeated every `every` periods, `count` times. A monthly meeting on a day that a month does not have moves to the last day of that month, but later months use the original day again. An unknown frequency, `every < 1` or `count < 1` raises `ValueError`.
5. `Calendar.cancel(id)` removes the whole booking. `Calendar.cancel(id, start=...)` removes only the occurrence that starts then. Both raise `KeyError` if there is nothing to remove.
6. `Calendar.free_slots(window, minimum)` returns the free `Interval`s inside `window` that last at least `minimum`, in order. Bookings can lie partly or wholly outside the window.
7. `Calendar.bookings()` returns `(interval, title, id)` tuples ordered by start, and changing the returned list does not change the calendar.

Run the tests with `python3 -m unittest discover -s tests -t .`. They cover only part of these rules.
