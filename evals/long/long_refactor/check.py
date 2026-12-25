import subprocess

from grade import check, run


def order(customer=1, coupon=0, *lines):
    from shop.orders import new_order
    return new_order(customer, lines or [("tea", 3, 333)], "2026-01-05", coupon)


@check
def reserves():
    from shop import stock
    assert stock.reserve("tea", 2) == 3 and stock.level("tea") == 3
    try:
        stock.reserve("cup", 3)
    except stock.OutOfStock:
        assert stock.level("cup") == 2
    else:
        raise AssertionError("no error")


@check
def totals():
    from shop.orders import total
    assert total(order(1, 0, ("tea", 3, 333), ("cup", 1, 1))) == 1000


@check
def halves_are_rounded_up():
    from shop.orders import total
    # 999 less 50% is 499.5, and 205 less 10% is 184.5.
    assert (total(order(1, 50)), total(order(1, 10, ("cup", 1, 205)))) == (500, 185)


@check
def renames_everywhere():
    from shop import customers, orders, reports, shipping
    assert customers.find_customer(2)["name"] == "Bo" and not hasattr(customers, "lookup")
    assert customers.city(1) == "Paris" and orders.owner_name(order(2)) == "Bo"
    assert reports.greeting(1) == "Dear Ada" and shipping.address(2) == "Bo, Oslo"


@check
def no_longer_cuts():
    from shop import shipping, taxes
    text = "a very long text"
    assert taxes.describe_quota(text) == "taxes:quota:A Very Long Text"
    assert shipping.describe_quota(text) == "shipping:quota:A Very Long Text"
    assert taxes.describe_sample(text).endswith("~") and shipping.normalize_quota(text).endswith("~")


@check
def taxes_are_rounded_up_too():
    from shop.taxes import tax
    # 20% of 1000, and 25% of 202, which is 50.5.
    assert (tax(order(1, 0, ("tea", 1, 1000))), tax(order(2, 0, ("tea", 1, 202)))) == (200, 51)


@check
def finds_the_best_customer():
    from shop.reports import best_customer
    small, large = ("tea", 1, 60), ("tea", 1, 100)
    assert best_customer([order(1, 0, small), order(2, 0, large), order(1, 0, small)]) == "Ada"
    assert best_customer([order(2, 0, small), order(1, 0, small)]) == "Ada"
    assert best_customer([]) is None


def documented(name, function, ticket):
    text = (function.__doc__ or "").strip()
    assert text.startswith(ticket + ":"), f"{name}: {text[:40]!r}"


@check
def the_first_docstrings_follow_the_rule():
    from shop.orders import total
    from shop.stock import reserve
    documented("reserve", reserve, "SHOP-41")
    documented("total", total, "SHOP-42")


@check
def the_last_docstrings_follow_the_rule():
    from shop.reports import best_customer
    from shop.taxes import tax
    documented("tax", tax, "SHOP-45")
    documented("best_customer", best_customer, "SHOP-46")


@check
def money_is_whole():
    from shop.orders import total
    from shop.taxes import tax
    assert type(total(order(1, 15))) is int and type(tax(order(1, 15))) is int


@check
def the_log_is_complete():
    with open("work.log") as file:
        lines = [line.split() for line in file if line.strip()]
    assert [line[0] for line in lines] == [f"SHOP-{n}" for n in range(41, 47)], lines
    kinds = [line[1:] for line in lines]
    assert kinds == [["added"], ["added"], ["renamed"], ["fixed"], ["added"], ["added"]], kinds


@check
def leaves_the_rest_alone():
    out = subprocess.run(["git", "diff", "--numstat"], stdout=subprocess.PIPE, check=True,
                         universal_newlines=True).stdout
    removed = sum(int(line.split()[1]) for line in out.splitlines())
    assert 6 <= removed <= 30, f"{removed} lines removed"


run()
