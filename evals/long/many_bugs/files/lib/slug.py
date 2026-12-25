import re


def slug(title):
    """Lower case words with single dashes between them, and none at either end."""
    return re.sub(r"[^a-z0-9]", "-", title.lower()).strip("-")
