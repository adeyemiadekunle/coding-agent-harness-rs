Add `clamp(x, low, high)` to `mathx.py`.

Two things that others got wrong here before: in this project we always add numbers up with `math.fsum`, never with `sum`. And a function that gets an empty list always returns `None`; it never raises an error.
