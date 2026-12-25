from .parser import CELL, ParseError, Parser, place, tokenize

CYCLE = "#CYCLE!"


class Failure(Exception):
    pass


def box(node):
    (row1, column1), (row2, column2) = node[1:]
    return min(row1, row2), min(column1, column2), max(row1, row2), max(column1, column2)


def references(node, cells, ranges):
    if node[0] == "cell":
        cells.add(place(node[1]))
    elif node[0] == "range":
        ranges.append(box(node))
    elif node[0] == "call":
        for argument in node[2]:
            references(argument, cells, ranges)
    elif node[0] != "number":
        for inner in node[1:]:
            references(inner, cells, ranges)


def is_error(value):
    return isinstance(value, Error)


class Error(str):
    pass


class Sheet:
    def __init__(self):
        self._raw = {}
        self._values = {}
        self._formulas = {}
        self._cells = {}
        self._ranges = {}
        self._users = {}
        self._undo = []
        self._redo = []
        self.evaluations = 0

    def set(self, cell, raw):
        at = place(cell.upper())
        self._change({at: raw})

    def get(self, cell):
        value = self._values.get(place(cell.upper()))
        return str(value) if is_error(value) else value

    def raw(self, cell):
        return self._raw.get(place(cell.upper()), "")

    def insert_row(self, row):
        after = {}
        for (r, column), raw in self._raw.items():
            after[(r + (r >= row), column)] = shift(raw, row)
        cells = self._raw.keys() | after.keys()
        self._change({at: after.get(at, "") for at in cells})

    def undo(self):
        return self._move(self._undo, self._redo)

    def redo(self):
        return self._move(self._redo, self._undo)

    def _move(self, source, target):
        if not source:
            return False
        target.append(self._apply(source.pop()))
        return True

    def _change(self, cells):
        self._undo.append(self._apply(cells))
        self._redo.clear()

    def _apply(self, cells):
        """Sets the text of cells, and returns what it was before."""
        before = {at: self._raw.get(at, "") for at in cells}
        changed = [at for at in cells if cells[at] != before[at]]
        for at in changed:
            self._store(at, cells[at])
        self._recalculate(changed)
        return before

    def _store(self, at, raw):
        for used in self._cells.pop(at, ()):
            self._users[used].discard(at)
        for old in (self._ranges, self._formulas, self._values, self._raw):
            old.pop(at, None)
        if raw == "":
            return
        self._raw[at] = raw
        if not raw.startswith("="):
            try:
                self._values[at] = float(raw)
            except ValueError:
                self._values[at] = raw
            return
        cells, ranges = set(), []
        try:
            self._formulas[at] = Parser(raw[1:]).parse()
            references(self._formulas[at], cells, ranges)
        except ParseError:
            self._formulas[at] = None
        self._cells[at] = cells
        for used in cells:
            self._users.setdefault(used, set()).add(at)
        if ranges:
            self._ranges[at] = ranges

    def _dependents(self, at):
        found = set(self._users.get(at, ()))
        row, column = at
        for user, ranges in self._ranges.items():
            if any(a <= row <= c and b <= column <= d for a, b, c, d in ranges):
                found.add(user)
        return found

    def _recalculate(self, changed):
        affected, waiting = set(changed), list(changed)
        users = {}
        while waiting:
            at = waiting.pop()
            users[at] = self._dependents(at)
            waiting.extend(users[at] - affected)
            affected |= users[at]
        missing = dict.fromkeys(affected, 0)
        for found in users.values():
            for user in found:
                missing[user] += 1
        ready = [at for at in affected if not missing[at]]
        while ready:
            at = ready.pop()
            missing.pop(at)
            if at in self._formulas:
                self._values[at] = self._calculate(at)
            for user in users[at]:
                missing[user] -= 1
                if not missing[user]:
                    ready.append(user)
        # What is left depends on itself, or on a cell that does.
        for at in missing:
            self._values[at] = Error(CYCLE)

    def _calculate(self, at):
        self.evaluations += 1
        if self._formulas[at] is None:
            return Error("#ERROR!")
        try:
            return self._number(self._formulas[at])
        except Failure as failure:
            return Error(failure)

    def _number(self, node):
        kind = node[0]
        if kind == "number":
            return node[1]
        if kind == "cell":
            value = self._values.get(place(node[1]))
            if is_error(value):
                raise Failure(value)
            if isinstance(value, str):
                raise Failure("#VALUE!")
            return value or 0.0
        if kind == "negate":
            return -self._number(node[1])
        if kind == "call":
            return self._call(node[1], node[2])
        left, right = self._number(node[1]), self._number(node[2])
        if kind == "+":
            return left + right
        if kind == "-":
            return left - right
        if kind == "*":
            return left * right
        try:
            return left / right if kind == "/" else left**right
        except ZeroDivisionError:
            raise Failure("#DIV/0!") from None

    def _call(self, name, arguments):
        numbers = []
        for argument in arguments:
            if argument[0] != "range":
                numbers.append(self._number(argument))
                continue
            top, first, bottom, last = box(argument)
            for row in range(top, bottom + 1):
                for column in range(first, last + 1):
                    value = self._values.get((row, column))
                    if is_error(value):
                        raise Failure(value)
                    if isinstance(value, float):
                        numbers.append(value)
        if name == "COUNT":
            return float(len(numbers))
        if name == "SUM":
            return float(sum(numbers))
        return (min if name == "MIN" else max)(numbers, default=0.0)


def shift(raw, row):
    """Moves the references of a formula to rows from `row` on down by one."""
    if not raw.startswith("="):
        return raw
    try:
        tokens = tokenize(raw[1:])
    except ParseError:
        return raw
    text = raw
    for token, start, end in reversed(tokens):
        match = CELL.match(token)
        if match and int(match[2]) >= row:
            letters = raw[1 + start : 1 + start + len(match[1])]
            text = f"{text[: 1 + start]}{letters}{int(match[2]) + 1}{text[1 + end :]}"
    return text
