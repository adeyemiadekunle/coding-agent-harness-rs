import unittest

from sheet import Sheet


def filled(**cells):
    sheet = Sheet()
    for cell, raw in cells.items():
        sheet.set(cell, raw)
    return sheet


def value(formula, **cells):
    return filled(**cells, Z9=formula).get("Z9")


class HiddenTest(unittest.TestCase):
    def test_kinds_of_values(self):
        sheet = filled(A1="1.5", A2="hello", A3="-2e3", A4="4")
        self.assertEqual([sheet.get(f"A{n}") for n in range(1, 6)], [1.5, "hello", -2000, 4, None])
        sheet.set("A4", "")
        self.assertIsNone(sheet.get("A4"))
        self.assertEqual(sheet.raw("A4"), "")

    def test_operators(self):
        for formula, expected in {
            "=-2^2": -4, "=2^3^2": 512, "=2^-1": 0.5, "=10-3-2": 5, "=16/4/2": 2, "=2*-3": -6,
            "=1+2*3": 7, "= ( 1 + 2 ) * 3 ": 9, "=--2": 2, "=2*3^2": 18, "=-(1+2)^2": -9,
        }.items():
            self.assertEqual(value(formula), expected, formula)

    def test_unreadable_formulas(self):
        for formula in ("=", "=1+", "=(1", "=1)", "=1 2", "=A1 B1", "=1$2", "=NOPE(1)", "=SUM(1", "=A1:A2", "=foo", "=1..2"):
            self.assertEqual(value(formula), "#ERROR!", formula)

    def test_functions(self):
        cells = dict(A1="3", A2="text", B2="-1")
        for formula, expected in {
            "=sum(a1:b3)": 2, "=SUM(B3:A1)": 2, "=SUM(B1:A3)": 2, "=MIN(A1:B3, -5)": -5, "=MAX(A1:B3)": 3,
            "=COUNT(A1:B3)": 2, "=COUNT(A1:B3, 1, 2*3)": 4, "=SUM(C1:C9)": 0, "=MIN(C1:C9)": 0, "=MAX(C1:C2)": 0,
            "=SUM(1, 2)*2": 6, "=SUM()": 0, "=SUM(A1, C5)": 3, "=SUM(MAX(1,2),3)": 5,
        }.items():
            self.assertEqual(value(formula, **cells), expected, formula)

    def test_errors(self):
        self.assertEqual(value("=A1+1", A1="text"), "#VALUE!")
        self.assertEqual(value("=-A1", A1="text"), "#VALUE!")
        self.assertEqual(value("=A1+1"), 1)
        self.assertEqual(value("=1/A1"), "#DIV/0!")
        self.assertEqual(value("=A1+B1", A1="=1/0", B1="=1+"), "#DIV/0!")
        self.assertEqual(value("=B1+A1", A1="=1/0", B1="=1+"), "#ERROR!")
        self.assertEqual(value("=SUM(A1:B2)", A2="=1/0", B1="=1+"), "#ERROR!")
        self.assertEqual(value("=COUNT(A1:A3)", A2="=1/0"), "#DIV/0!")

    def test_cycles(self):
        sheet = filled(A1="=B1", B1="=C1+1", C1="=A1", D1="=A1*2", E1="5")
        for cell in ("A1", "B1", "C1", "D1"):
            self.assertEqual(sheet.get(cell), "#CYCLE!", cell)
        sheet.set("C1", "=E1")
        self.assertEqual([sheet.get(c) for c in ("A1", "B1", "C1", "D1")], [6, 6, 5, 12])
        self.assertEqual(value("=Z9"), "#CYCLE!")
        self.assertEqual(value("=SUM(Z1:Z20)"), "#CYCLE!")

    def test_only_dependents_are_calculated_once(self):
        sheet = filled(A1="1", B1="=A1", C1="=A1", D1="=B1+C1", E1="=D1+A1", F1="=G1", H1="=SUM(A1:A5)")
        before = sheet.evaluations
        sheet.set("A1", "2")
        self.assertEqual(sheet.get("E1"), 6)
        self.assertEqual(sheet.evaluations - before, 5)
        sheet.set("X1", "9")
        self.assertEqual(sheet.evaluations - before, 5)
        sheet.set("A4", "3")
        self.assertEqual(sheet.get("H1"), 5)
        self.assertEqual(sheet.evaluations - before, 6)

    def test_a_long_chain(self):
        sheet = Sheet()
        for row in range(1500, 1, -1):
            sheet.set(f"A{row}", f"=A{row - 1}+1")
        before = sheet.evaluations
        sheet.set("A1", "1")
        self.assertEqual(sheet.get("A1500"), 1500)
        self.assertEqual(sheet.evaluations - before, 1499)

    def test_insert_row(self):
        sheet = filled(A1="1", A2="2", A3="3", B1="= sum( a1:A3 ) + a3", C5="=SUM(A3:A2)", D1="=A1", E1="see A3")
        sheet.insert_row(3)
        self.assertEqual(sheet.raw("B1").replace("a", "A"), "= sum( A1:A4 ) + A4")
        self.assertEqual(sheet.raw("C6").upper(), "=SUM(A4:A2)")
        self.assertEqual((sheet.raw("C5"), sheet.raw("D1"), sheet.raw("E1")), ("", "=A1", "see A3"))
        self.assertEqual((sheet.get("B1"), sheet.get("A3"), sheet.get("A4")), (9, None, 3))
        sheet.set("A3", "10")
        self.assertEqual((sheet.get("B1"), sheet.get("C6")), (19, 15))
        # Before the first row and after the last one, a range keeps its size.
        sheet = filled(A2="1", A3="2", B9="=SUM(A2:A3)")
        sheet.insert_row(4)
        self.assertEqual(sheet.raw("B10"), "=SUM(A2:A3)")
        sheet.insert_row(2)
        self.assertEqual(sheet.raw("B11"), "=SUM(A3:A4)")

    def test_undo_and_redo(self):
        sheet = Sheet()
        self.assertFalse(sheet.undo())
        self.assertFalse(sheet.redo())
        sheet.set("A1", "1")
        sheet.set("B1", "=A1+A2")
        sheet.insert_row(1)
        sheet.set("A2", "5")
        self.assertEqual(sheet.get("B2"), 5)
        for _ in range(2):
            self.assertTrue(sheet.undo())
        self.assertEqual((sheet.raw("B1"), sheet.get("B1"), sheet.get("B2")), ("=A1+A2", 1, None))
        self.assertTrue(sheet.redo())
        self.assertEqual((sheet.raw("B2"), sheet.get("B2")), ("=A2+A3", 1))
        sheet.set("A3", "4")
        self.assertFalse(sheet.redo())
        self.assertEqual(sheet.get("B2"), 5)
        for _ in range(4):
            self.assertTrue(sheet.undo())
        self.assertFalse(sheet.undo())
        self.assertIsNone(sheet.get("A1"))


if __name__ == "__main__":
    unittest.main()
