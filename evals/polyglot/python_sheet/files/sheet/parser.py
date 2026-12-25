import re

TOKEN = re.compile(r"\d+(?:\.\d+)?|[A-Z]+\d+|[A-Z]+|[-+*/^(),:]")


class ParseError(Exception):
    pass


def tokenize(text):
    return TOKEN.findall(text)


class Parser:
    """Turns a formula into tuples, such as ("+", ("number", 1.0), ("cell", "A1"))."""

    def __init__(self, text):
        self.tokens = tokenize(text)
        self.at = 0

    def peek(self):
        return self.tokens[self.at] if self.at < len(self.tokens) else None

    def take(self):
        token = self.peek()
        self.at += 1
        return token

    def parse(self):
        return self.sum()

    def sum(self):
        left = self.product()
        while self.peek() in ("+", "-"):
            left = (self.take(), left, self.product())
        return left

    def product(self):
        left = self.value()
        while self.peek() in ("*", "/", "^"):
            left = (self.take(), left, self.value())
        return left

    def value(self):
        token = self.take()
        if token is None:
            raise ParseError("the formula ends too early")
        if token == "-":
            return ("negate", self.value())
        if token == "(":
            inner = self.sum()
            self.take()
            return inner
        if token[0].isdigit():
            return ("number", float(token))
        if token[-1].isdigit():
            return ("cell", token)
        raise ParseError(f"unexpected {token}")
