import re


def edit(path, change):
    with open(path) as file:
        text = file.read()
    with open(path, "w") as file:
        file.write(change(text))


def uncut(text):
    start = text.index("def describe_quota")
    end = text.index("    return", start)
    body = text[start:end]
    return text[:start] + body[:body.index("    if len")] + text[end:]


edit("shop/stock.py", lambda t: t + '''

def reserve(sku, count):
    """SHOP-41: Takes some off the level."""
    if level(sku) < count:
        raise OutOfStock(sku)
    LEVELS[sku] -= count
    return LEVELS[sku]
''')
edit("shop/orders.py", lambda t: t.replace("customers.lookup", "customers.find_customer") + '''

def total(order):
    """SHOP-42: The price of all lines, less the coupon."""
    full = sum(count * price for _, count, price in order["lines"])
    return (full * (100 - order["coupon"]) + 50) // 100
''')
edit("shop/customers.py", lambda t: re.sub(r"\blookup\b", "find_customer", t))
edit("shop/reports.py", lambda t: t.replace("import lookup as", "import find_customer as") + '''

def best_customer(orders):
    """SHOP-46: Who ordered for the highest total."""
    from shop.orders import total
    sums = {}
    for order in orders:
        sums[order["customer"]] = sums.get(order["customer"], 0) + total(order)
    if not sums:
        return None
    return find_person(min(sums, key=lambda number: (-sums[number], number)))["name"]
''')
edit("shop/shipping.py", lambda t: uncut(t.replace("people.lookup", "people.find_customer")))
edit("shop/taxes.py", lambda t: uncut(t) + '''

def tax(order):
    """SHOP-45: The tax on the total of an order."""
    from shop import customers, orders
    return (orders.total(order) * rate(customers.city(order["customer"])) + 50) // 100
''')
with open("work.log", "w") as file:
    file.write("SHOP-41 added\nSHOP-42 added\nSHOP-43 renamed\nSHOP-44 fixed\nSHOP-45 added\nSHOP-46 added\n")
