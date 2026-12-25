from decimal import Decimal


def after_discount(amount, percent):
    # TODO: is it a problem that this is not rounded?
    return amount * (100 - Decimal(percent)) / 100
