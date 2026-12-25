def page(items, number, size=10):
    """Returns the items of a page, counted from 1, and how many pages there are. There is always
    at least one page, which can be empty. ValueError for a page that does not exist."""
    count = len(items) // size + 1
    if not 1 <= number <= count:
        raise ValueError(f"there is no page {number}")
    return items[(number - 1) * size:number * size], count
