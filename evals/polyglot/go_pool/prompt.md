The `pool` package runs work in parallel and retries it. It has bugs and missing parts. Make it follow these rules, and keep the exported names and signatures:

1. `Map` calls `fn` for every item with at most `limit` calls running at once, and returns the results in the order of the items. A `limit` below 1 means 1.
2. When a call fails, `Map` cancels the context that the other calls received, starts no further items, waits for the running calls to end, and returns nil results with the error of the call that failed first in time, wrapped so that `errors.Is` finds it and its text contains the item's index.
3. When the caller's context ends, `Map` starts no further items, waits for the running calls, and returns nil results with an error that matches `ctx.Err()`. This also holds if the context ended before the first item. If every item had already succeeded, the results are returned.
4. A panic in `fn` becomes an error that contains the panic's text. It does not crash the program.
5. `Map` leaves no goroutines behind. With no items it returns an empty, non-nil slice.
6. `Retry` calls `fn` until it succeeds, at most `Attempts` times (below 1 means 1), and waits `Delay` before the second call, doubling the wait after each failure up to `MaxDelay` (0 means no maximum). It returns the last error. It does not wait after the last attempt.
7. `Retry` stops at once on an error wrapped with `Permanent`, and returns the original error without the wrapper. `Permanent(nil)` is nil.
8. When the context ends, `Retry` stops, also in the middle of a wait, and returns an error that matches both `ctx.Err()` and the last error of `fn`, if there was one. It does not call `fn` with a context that has already ended.

Run the tests with `go test ./...`. They cover only part of these rules. Use only the standard library.
