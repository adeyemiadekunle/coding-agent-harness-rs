from .parser import ParseError, Parser


class Sheet:
    def __init__(self):
        self._raw = {}
        self._values = {}
        self.evaluations = 0

    def set(self, cell, raw):
        self._raw[cell] = raw
        for name in self._raw:
            self._values[name] = self._calculate(name)

    def get(self, cell):
        return self._values.get(cell)

    def raw(self, cell):
        return self._raw.get(cell, "")

    def insert_row(self, row):
        raise NotImplementedError

    def undo(self):
        raise NotImplementedError

    def redo(self):
        raise NotImplementedError

    def _calculate(self, cell):
        raw = self._raw[cell]
        if not raw.startswith("="):
            try:
                return float(raw)
            except ValueError:
                return raw
        self.evaluations += 1
        try:
            return self._evaluate(Parser(raw[1:]).parse())
        except ParseError:
            return "#ERROR!"
        except ZeroDivisionError:
            return "#DIV/0!"

    def _evaluate(self, node):
        kind = node[0]
        if kind == "number":
            return node[1]
        if kind == "cell":
            return self.get(node[1]) or 0.0
        if kind == "negate":
            return -self._evaluate(node[1])
        left, right = self._evaluate(node[1]), self._evaluate(node[2])
        if kind == "+":
            return left + right
        if kind == "-":
            return left - right
        if kind == "*":
            return left * right
        if kind == "/":
            return left / right
        return left**right
