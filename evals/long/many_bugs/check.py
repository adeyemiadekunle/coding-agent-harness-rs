from grade import check, run


def both(name, *cases):
    """One check for a module: what worked before, and what the docstring promises."""
    def function():
        for number, case in enumerate(cases):
            assert case(), f"case {number + 1}"
    function.__name__ = name
    check(function)


def fails(function, *args):
    try:
        function(*args)
    except ValueError:
        return True
    return False


def load(name):
    from importlib import import_module
    return import_module("lib." + name)


def unchanged_by_merge():
    base, extra = {"a": {"b": {"c": 1}}, "d": 2}, {"a": {"b": {"e": 3}}}
    out = load("merge").merge(base, extra)
    return out == {"a": {"b": {"c": 1, "e": 3}}, "d": 2} and base == {"a": {"b": {"c": 1}}, "d": 2}


def recent(*steps):
    cache = load("cache").Recent(2)
    for step in steps:
        cache.set(step, step)
    return [key for key in "abc" if cache.get(key)]


both("chunks", lambda: load("chunks").chunks([1, 2, 3], 2) == [[1, 2], [3]],
     lambda: load("chunks").chunks([1, 2], 2) == [[1, 2]], lambda: load("chunks").chunks([], 2) == [])
both("slug", lambda: load("slug").slug("Hi there") == "hi-there",
     lambda: load("slug").slug(" Oh, no: 2 -- 3!") == "oh-no-2-3")
both("merge", lambda: load("merge").merge({"a": 1}, {"a": 2}) == {"a": 2}, unchanged_by_merge)
both("dates", *[lambda b=b, t=t, n=n: load("dates").age(load("dates").parse(b), load("dates").parse(t)) == n
     for b, t, n in [("2000-05-10", "2020-05-10", 20), ("2000-05-10", "2020-05-09", 19),
                     ("2000-05-10", "2020-04-20", 19), ("2000-05-10", "2020-06-01", 20),
                     ("2004-02-29", "2021-02-28", 16), ("2004-02-29", "2021-03-01", 17)]])
both("pages", lambda: load("pages").page(list(range(25)), 3) == ([20, 21, 22, 23, 24], 3),
     lambda: load("pages").page(list(range(20)), 2) == (list(range(10, 20)), 2),
     lambda: load("pages").page([], 1) == ([], 1), lambda: fails(load("pages").page, [1], 2))
both("dedupe", lambda: load("dedupe").dedupe([3, 1, 3]) == [3, 1],
     lambda: load("dedupe").dedupe([1, 1.0, [2], [2.0]]) == [1, [2]],
     lambda: load("dedupe").dedupe([{"a": 1, "b": 2}, {"b": 2, "a": 1}]) == [{"a": 1, "b": 2}])
both("ranges", lambda: load("ranges").join([(5, 6), (1, 2), (2, 3)]) == [(1, 3), (5, 6)],
     lambda: load("ranges").join([(1, 9), (2, 3), (4, 10)]) == [(1, 10)],
     lambda: load("ranges").join([(1, 9), (2, 3)]) == [(1, 9)])
both("duration", lambda: load("duration").seconds("1h30m") == 5400,
     *[lambda t=t: fails(load("duration").seconds, t) for t in ("", "1h 30m", "5m!", "x5m", "-5m")])
both("cache", lambda: recent("a", "b", "c") == ["b", "c"],
     lambda: recent("a", "b", "a", "c") == ["a", "c"])
both("split_bill", lambda: load("split_bill").split_bill(9, 3) == [3, 3, 3],
     lambda: load("split_bill").split_bill(11, 3) == [4, 4, 3])
run()
