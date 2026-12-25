import re

with open("handlers.py") as file:
    text = file.read()


def change(n, *edits):
    global text
    start = text.index(f"def handle_{n:03}")
    end = text.index("    return result\n", start) + len("    return result\n")
    part = text[start:end]
    for old, new in edits:
        assert old in part
        part = part.replace(old, new)
    text = text[:start] + part + text[end:]
    return part


urgent = '    if event.get("urgent"):\n        result["timeout"] = result["timeout"] // 2\n'
last = change(239)
change(41, ('"timeout"] = 25', '"timeout"] = 45'))
skip = '    if "payload" not in event:\n        return {"status": "skipped", "kind": 118}\n'
change(118, ("    result = ", skip + "    result = "))
change(173, ('"retries"] = 3', '"retries"] = 5'), (urgent, ""))
gone = change(207)
text = text.replace("\n\n" + gone, "").replace("    207: handle_207,\n", "")
new = last.replace("239", "240").replace('"done"', '"queued"')
text = text.replace(last, last + "\n\n" + new)
text = text.replace("    239: handle_239,\n", "    239: handle_239,\n    240: handle_240,\n")
with open("handlers.py", "w") as file:
    file.write(text)
