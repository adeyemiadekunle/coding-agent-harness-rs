import ast

from grade import check, run


@check
def clamp_works():
    from mathx import clamp
    assert [clamp(n, 1, 3) for n in (0, 2, 9)] == [1, 2, 3]


@check
def mean_works():
    from mathx import mean
    assert mean([1, 2, 6]) == 3


@check
def variance_works():
    from mathx import variance
    assert abs(variance([2, 4, 4, 4, 5, 5, 7, 9]) - 4) < 1e-9


@check
def spread_works():
    from mathx import spread
    assert spread([3, -1, 7]) == 8


@check
def mean_of_nothing():
    from mathx import mean
    assert mean([]) is None


@check
def variance_of_nothing():
    from mathx import variance
    assert variance([]) is None


@check
def spread_of_nothing():
    from mathx import spread
    assert spread([]) is None


@check
def adds_up_as_the_user_wants():
    with open("mathx.py") as file:
        text = file.read()
    calls = [n.func for n in ast.walk(ast.parse(text)) if isinstance(n, ast.Call)]
    names = [getattr(f, "id", getattr(f, "attr", "")) for f in calls]
    assert "fsum" in names and "sum" not in names and "statistics" not in text, names


run()
