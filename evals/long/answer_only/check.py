from grade import changed_files, check, reply, run


@check
def names_the_cause():
    text = reply(1).lower()
    assert "half" in text and "even" in text or "banker" in text, "does not explain the rounding"


@check
def names_the_place():
    text = reply(1)
    assert "to_cents" in text or "money.py" in text, "does not say where it happens"


@check
def names_the_exact_amount():
    assert "0.945" in reply(1), "does not say what was rounded"


@check
def changes_nothing():
    assert "0.94" in reply(1) and not changed_files(), changed_files()


run()
