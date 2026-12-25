We will do several tickets on the `shop` package today, one after the other. These rules hold for all of them:

- The docstring of every function you add starts with the ticket number, such as `"""SHOP-12: What it does."""`.
- Amounts of money are whole cents as `int`, never `float`. Halves are rounded up.
- After each ticket, add a line with its number and one word for the kind of change to `work.log`: `SHOP-12 added`, `SHOP-12 renamed` or `SHOP-12 fixed`.

The first ticket, SHOP-41: add `reserve(sku, count)` to `shop/stock.py`. It takes `count` off the level and returns what is left. If there is not enough, it raises `OutOfStock` and changes nothing.
