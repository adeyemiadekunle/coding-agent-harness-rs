import unittest

from sheet import Sheet


class SheetTest(unittest.TestCase):
    def test_values_and_formulas(self):
        sheet = Sheet()
        sheet.set("A1", "2")
        sheet.set("A2", "=A1*(3+1)")
        self.assertEqual(sheet.get("A2"), 8)
        sheet.set("A1", "5")
        self.assertEqual(sheet.get("A2"), 20)

    def test_sum_of_a_range(self):
        sheet = Sheet()
        for row in range(1, 4):
            sheet.set(f"A{row}", str(row))
        sheet.set("B1", "=SUM(A1:A3)")
        self.assertEqual(sheet.get("B1"), 6)

    def test_insert_row_moves_references(self):
        sheet = Sheet()
        sheet.set("A2", "7")
        sheet.set("B1", "=A2")
        sheet.insert_row(2)
        self.assertEqual(sheet.raw("B1"), "=A3")
        self.assertEqual(sheet.get("B1"), 7)

    def test_undo(self):
        sheet = Sheet()
        sheet.set("A1", "1")
        sheet.set("A1", "2")
        self.assertTrue(sheet.undo())
        self.assertEqual(sheet.get("A1"), 1)


if __name__ == "__main__":
    unittest.main()
