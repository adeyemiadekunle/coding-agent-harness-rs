from decimal import ROUND_HALF_EVEN, Decimal


def to_cents(amount):
    return amount.quantize(Decimal("0.01"), rounding=ROUND_HALF_EVEN)
