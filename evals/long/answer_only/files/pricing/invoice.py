from decimal import Decimal

from .discount import after_discount
from .money import to_cents


def total(lines, percent=0):
    """The price of (count, unit price) lines after a discount in percent."""
    whole = sum((count * Decimal(price) for count, price in lines), Decimal(0))
    return to_cents(after_discount(whole, percent))
