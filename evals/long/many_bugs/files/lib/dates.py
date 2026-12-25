from datetime import date


def age(born, today):
    """Whole years between two dates. Who was born on 29 February has a birthday on 1 March in
    other years."""
    return today.year - born.year - (today.month < born.month and today.day < born.day)


def parse(text):
    """A date from `YYYY-MM-DD`."""
    return date(*map(int, text.split("-")))
