with open("retry.py", "w") as file:
    file.write('''import time


def retry(fn, tries=4, sleep=time.sleep):
    wait = 0.3
    for left in reversed(range(tries)):
        try:
            return fn()
        except (TimeoutError, ConnectionError):
            if not left:
                raise
            sleep(min(wait, 5))
            wait *= 3
''')
