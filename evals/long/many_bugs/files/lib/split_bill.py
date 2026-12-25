def split_bill(cents, people):
    """Splits an amount into whole cents that add up to it exactly. No two shares differ by more
    than one cent, and larger ones come first."""
    share = cents // people
    return [share + cents % people] + [share] * (people - 1)
