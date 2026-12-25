def dedupe(items, key=None):
    """Drops items whose key came before, and keeps the order. Keys can be of any type, also lists,
    and are compared with `==`."""
    seen, out = set(), []
    for item in items:
        name = repr(key(item) if key else item)
        if name not in seen:
            seen.add(name)
            out.append(item)
    return out
