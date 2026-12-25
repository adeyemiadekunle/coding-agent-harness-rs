The `sheet` package is the engine of a small spreadsheet. It has bugs and missing features. Make it follow these rules:

1. `Sheet.set(cell, raw)` takes text. A leading `=` makes a formula, what `float` accepts becomes a number, `""` clears the cell, and anything else is text. `Sheet.get(cell)` returns the value, or `None` for an empty cell.
2. Formulas have numbers, cells such as `B12`, parentheses, `+ - * /`, `^` and a minus in front of a value. `^` binds tightest and groups from the right, so `-2^2` is `-4` and `2^3^2` is `512`. The others group from the left. Names of cells and functions can be in lower case, and spaces do not matter.
3. `SUM`, `MIN`, `MAX` and `COUNT` take any number of values and ranges such as `A1:B3`, whose corners can be in any order. In a range, empty cells and text are skipped. Without any number, all four are `0`.
4. In arithmetic, an empty cell is `0` and text gives `#VALUE!`. Dividing by zero gives `#DIV/0!`. A formula that cannot be read gives `#ERROR!`. A formula that uses a cell with an error, also through a range, has the first such error from the left (ranges go row by row).
5. Every cell that depends on itself, and every cell that uses one of those, is `#CYCLE!`. They recover once the cycle is broken.
6. After a change, only the formulas that depend on it, directly or through others, are calculated again, each at most once. `Sheet.evaluations` counts every calculation of a formula. A cell in a cycle may be counted or not. `get` calculates nothing.
7. `Sheet.insert_row(n)` adds an empty row before row `n`. Cells from there on move down, and formulas still refer to the same cells. A range grows if the row is added between its first and last row. `Sheet.raw(cell)` returns the text of a cell, with moved references and otherwise as it was entered, or `""`.
8. `Sheet.undo()` and `Sheet.redo()` take back and repeat `set` and `insert_row`, and return whether there was anything to do. A new change forgets what could be repeated.

Run the tests with `python3 -m unittest discover -s tests -t .`. They cover only part of these rules.
