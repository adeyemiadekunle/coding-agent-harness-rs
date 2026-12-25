with open("mathx.py", "a") as file:
    file.write('''

def clamp(x, low, high):
    return max(low, min(x, high))


def mean(values):
    return math.fsum(values) / len(values) if values else None


def variance(values):
    if not values:
        return None
    middle = math.fsum(values) / len(values)
    return math.fsum((v - middle) ** 2 for v in values) / len(values)


def spread(values):
    return max(values) - min(values) if values else None
''')
