import re

TOKEN = re.compile(r"\s*(?:(\d+(?:\.\d+)?|[A-Za-z]+[1-9]\d*|[A-Za-z]+|[-+*/^(),:]))")
CELL = re.compile(r"([A-Z]+)([1-9]\d*)$")
FUNCTIONS = ("SUM", "MIN", "MAX", "COUNT")


class ParseError(Exception):
    pass


def tokenize(text):
    """Returns (token, start, end) for each token."""
    text = text.rstrip()
    tokens, at = [], 0
    while at < len(text):
        match = TOKEN.match(text, at)
        if not match:
            raise ParseError(f"unexpected {text[at:]}")
        tokens.append((match[1].upper(), match.start(1), match.end(1)))
        at = match.end()
    return tokens


def place(cell):
    column, row = CELL.match(cell).groups()
    number = 0
    for letter in column:
        number = number * 26 + ord(letter) - 64
    return int(row), number


class Parser:
    """Turns a formula into tuples, such as ("+", ("number", 1.0), ("cell", "A1"))."""

    def __init__(self, text):
        self.tokens = [token for token, _, _ in tokenize(text)]
        self.at = 0

    def peek(self):
        return self.tokens[self.at] if self.at < len(self.tokens) else None

    def take(self, expected=None):
        token = self.peek()
        if token is None or expected not in (None, token):
            raise ParseError(f"unexpected {token}")
        self.at += 1
        return token

    def parse(self):
        node = self.sum()
        if self.peek() is not None:
            raise ParseError(f"unexpected {self.peek()}")
        return node

    def sum(self):
        left = self.product()
        while self.peek() in ("+", "-"):
            left = (self.take(), left, self.product())
        return left

    def product(self):
        left = self.negation()
        while self.peek() in ("*", "/"):
            left = (self.take(), left, self.negation())
        return left

    def negation(self):
        if self.peek() == "-":
            self.take()
            return ("negate", self.negation())
        left = self.value()
        if self.peek() == "^":
            return (self.take(), left, self.negation())
        return left

    def value(self):
        token = self.take()
        if token == "(":
            inner = self.sum()
            self.take(")")
            return inner
        if token[0].isdigit():
            return ("number", float(token))
        if CELL.match(token):
            return ("cell", token)
        if token in FUNCTIONS:
            self.take("(")
            arguments = []
            while self.peek() != ")":
                if arguments:
                    self.take(",")
                arguments.append(self.argument())
            self.take(")")
            return ("call", token, arguments)
        raise ParseError(f"unexpected {token}")

    def argument(self):
        if self.tokens[self.at + 1 : self.at + 2] == [":"]:
            first, _, last = self.take(), self.take(), self.take()
            if not (CELL.match(first) and CELL.match(last)):
                raise ParseError("a range needs two cells")
            return ("range", place(first), place(last))
        return self.sum()
