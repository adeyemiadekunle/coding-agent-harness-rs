Make these five changes in `handlers.py`, and no others:

1. `handle_041` has a timeout of 45 instead of 25.
2. `handle_118` returns `{"status": "skipped", "kind": 118}` if the event has no `"payload"`. It does so after the check of the kind.
3. `handle_173` tries 5 times instead of 3, and an urgent event does not change its timeout.
4. `handle_207` goes away, also from `HANDLERS`.
5. There is a new `handle_240` for kind 240 after the last one. It is like `handle_239`, but its status is `"queued"`.
