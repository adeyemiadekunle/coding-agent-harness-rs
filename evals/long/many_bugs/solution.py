def edit(name, old, new):
    path = f"lib/{name}.py"
    with open(path) as file:
        text = file.read()
    assert text.count(old) == 1, name
    with open(path, "w") as file:
        file.write(text.replace(old, new))


edit("chunks", "len(items) + 1", "len(items)")
edit("slug", "[^a-z0-9]", "[^a-z0-9]+")
edit("merge", "out[key].update(value)", "out[key] = merge(out[key], value)")
edit("dates", "(today.month < born.month and today.day < born.day)",
     "((today.month, today.day) < (born.month, born.day))")
edit("pages", "len(items) // size + 1", "max(1, -(-len(items) // size))")
edit("dedupe", "seen, out = set(), []", "seen, out = [], []")
edit("dedupe", "repr(key(item) if key else item)", "key(item) if key else item")
edit("dedupe", "seen.add", "seen.append")
edit("ranges", "(out[-1][0], end)", "(out[-1][0], max(out[-1][1], end))")
edit("duration", "    parts =", "    if not re.fullmatch(r\"(\\d+[hms])+\", text):\n"
     "        raise ValueError(f\"not a duration: {text!r}\")\n    parts =")
edit("cache", "        self.entries[key] = value\n        while",
     "        self.entries.pop(key, None)\n        self.entries[key] = value\n        while")
edit("split_bill", "[share + cents % people] + [share] * (people - 1)",
     "[share + (n < cents % people) for n in range(people)]")
