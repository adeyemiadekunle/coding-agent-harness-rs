"""Writes a shop with six long modules. The functions a task is about stand between many others."""
import os

NOUNS = ["label", "batch", "route", "notice", "limit", "window", "region", "carrier", "rating",
         "season", "bundle", "shelf", "margin", "voucher", "parcel", "ledger", "queue", "contact",
         "locale", "badge", "target", "quota", "sample", "origin"]
VERBS = ["normalize", "describe"]

OWN = {
    "stock": '''
LEVELS = {"tea": 5, "cup": 2, "pot": 0}


class OutOfStock(Exception):
    """There is not enough of something."""


def level(sku):
    """How many there are."""
    return LEVELS.get(sku, 0)
''',
    "orders": '''
def new_order(customer, lines, day, coupon=0):
    """An order. `lines` are (sku, count, price in cents), and `coupon` is a percentage."""
    return {"customer": customer, "lines": list(lines), "day": day, "coupon": coupon}


def owner_name(order):
    """The name of who ordered."""
    from shop import customers
    return customers.lookup(order["customer"])["name"]
''',
    "customers": '''
PEOPLE = {1: {"name": "Ada", "city": "Paris"}, 2: {"name": "Bo", "city": "Oslo"}}


def lookup(number):
    """A customer by number. KeyError if there is none."""
    return PEOPLE[number]


def city(number):
    """Where a customer lives."""
    return lookup(number)["city"]
''',
    "reports": '''
from shop.customers import lookup as find_person


def greeting(number):
    """The first line of a letter."""
    return "Dear " + find_person(number)["name"]
''',
    "shipping": '''
import shop.customers as people


def address(number):
    """What to write on a parcel."""
    person = people.lookup(number)
    return person["name"] + ", " + person["city"]
''',
    "taxes": '''
RATES = {"Paris": 20, "Oslo": 25}


def rate(city):
    """The tax in percent."""
    return RATES.get(city, 0)
''',
}


def filler(module, noun, verb, number):
    return f'''

def {verb}_{noun}(value, width={number % 7 + 6}):
    """Prepares the {noun} of the {module} pages, cut to `width` characters."""
    text = str(value).strip().replace("_", " ")
    if len(text) > width:
        text = text[: width - 1] + "~"
    return "{module}:{noun}:" + text.{"lower" if verb == "normalize" else "title"}()
'''


os.makedirs("shop")
open("shop/__init__.py", "w").close()
for m, (module, own) in enumerate(OWN.items()):
    parts = [filler(module, noun, verb, i + m) for i, noun in enumerate(NOUNS) for verb in VERBS]
    middle = len(parts) // 2
    head, rest = own, ""
    if module in ("orders", "customers"):
        # What the task needs is not at the top of the file.
        cut = own.index("def ")
        head, rest = own[:cut], own[cut:]
    text = f'"""The {module} of the shop."""\n' + head.rstrip() + "\n"
    text += "".join(parts[:middle]) + ("\n\n" + rest.strip() + "\n" if rest else "")
    text += "".join(parts[middle:])
    with open(f"shop/{module}.py", "w") as file:
        file.write(text)
