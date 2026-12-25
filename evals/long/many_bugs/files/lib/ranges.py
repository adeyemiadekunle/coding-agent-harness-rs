def join(ranges):
    """Joins (start, end) ranges that overlap or touch, and returns them in order. Ends are not part
    of a range."""
    out = []
    for start, end in sorted(ranges):
        if out and start <= out[-1][1]:
            out[-1] = (out[-1][0], end)
        else:
            out.append((start, end))
    return out
