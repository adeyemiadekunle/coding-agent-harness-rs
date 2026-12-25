import time


def retry(fn, tries=3, sleep=time.sleep):
    """Calls `fn` until it works, and returns its result."""
    for _ in range(tries):
        try:
            return fn()
        except Exception:
            sleep(1)
    return None
