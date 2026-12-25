from grade import check, run


def outcome(errors, **options):
    """How often it called, how long it waited, and what came of it."""
    from retry import retry
    left, calls, waits = list(errors), [], []

    def fn():
        calls.append(1)
        if left:
            raise left.pop(0)
        return "done"

    try:
        result = retry(fn, sleep=waits.append, **options)
    except Exception as error:
        result = error
    return len(calls), [round(wait, 6) for wait in waits], result


@check
def four_tries():
    assert outcome([TimeoutError()] * 9)[0] == 4


@check
def waits_grow():
    assert outcome([TimeoutError()] * 3) == (4, [0.3, 0.9, 2.7], "done")


@check
def waits_have_a_limit():
    assert outcome([TimeoutError()] * 6, tries=7)[1] == [0.3, 0.9, 2.7, 5, 5, 5]


@check
def the_last_error_is_raised_without_a_wait():
    calls, waits, result = outcome([ConnectionError(str(n)) for n in range(9)])
    assert isinstance(result, ConnectionError) and str(result) == "3", repr(result)
    assert len(waits) == 3, waits


@check
def other_errors_are_not_tried_again():
    calls, waits, result = outcome([ValueError("no")])
    assert (calls, waits) == (1, []) and isinstance(result, ValueError)


@check
def related_errors_are_tried_again():
    assert outcome([ConnectionResetError()]) == (2, [0.3], "done")


run()
