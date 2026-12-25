import re

from grade import check, run


def parts(text):
    """The handlers by number, and the rest."""
    found = re.split(r"\n(?=def handle_|HANDLERS)", text)
    named = {re.match(r"def handle_(\d+)|", part).group(1) or part[:8]: part.strip() for part in found}
    return named


def result(n, **event):
    import handlers
    return handlers.HANDLERS[n]({"kind": n, **event})


@check
def changes_a_timeout():
    assert result(41) == {"status": "done", "kind": 41, "timeout": 45, "retries": 3}
    assert result(41, urgent=True)["timeout"] == 22


@check
def skips_without_a_payload():
    assert result(118) == {"status": "skipped", "kind": 118}
    assert result(118, payload="x") == {"status": "done", "kind": 118, "timeout": 30, "retries": 2}


@check
def checks_the_kind_first():
    import handlers
    try:
        handlers.handle_118({"kind": 5})
    except KeyError:
        assert result(118)["status"] == "skipped"
    else:
        raise AssertionError("no error")


@check
def ignores_urgency():
    wanted = {"status": "done", "kind": 173, "timeout": 25, "retries": 5}
    assert result(173) == wanted and result(173, urgent=True) == wanted


@check
def removes_one():
    import handlers
    assert not hasattr(handlers, "handle_207") and 207 not in handlers.HANDLERS
    assert 206 in handlers.HANDLERS and 208 in handlers.HANDLERS


@check
def adds_one():
    assert result(240) == {"status": "queued", "kind": 240, "timeout": 35, "retries": 3}
    assert result(240, urgent=True)["timeout"] == 17


@check
def leaves_the_rest_alone():
    from setup import text
    with open("handlers.py") as file:
        now, before = parts(file.read()), parts(text())
    assert now != before, "nothing was done"
    touched = {"041", "118", "173", "207", "240", "HANDLERS"}
    wrong = [n for n in before if n not in touched and before[n] != now.get(n)]
    assert not wrong, wrong[:5]


run()
