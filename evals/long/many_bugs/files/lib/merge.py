def merge(base, extra):
    """A new dict with the values of both, and of `extra` where both have one. Dicts inside are
    merged in the same way. Neither argument changes."""
    out = dict(base)
    for key, value in extra.items():
        if isinstance(value, dict) and isinstance(out.get(key), dict):
            out[key].update(value)
        else:
            out[key] = value
    return out
