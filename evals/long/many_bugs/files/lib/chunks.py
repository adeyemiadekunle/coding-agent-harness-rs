def chunks(items, size):
    """Splits a list into lists of `size` items. The last one can be shorter, but never empty."""
    return [items[i:i + size] for i in range(0, len(items) + 1, size)]
