"""Writes one file of about 3,000 lines, in which every part looks like the others."""

COUNT = 240


def handler(n):
    return f'''

def handle_{n:03}(event):
    """Handles events of kind {n:03}."""
    if event.get("kind") != {n}:
        raise KeyError(event.get("kind"))
    result = {{"status": "done", "kind": {n}}}
    result["timeout"] = {20 + n % 4 * 5}
    result["retries"] = {n % 3 + 1}
    if event.get("urgent"):
        result["timeout"] = result["timeout"] // 2
    return result
'''


def text():
    out = '"""What happens with each kind of event."""\n' + "".join(map(handler, range(COUNT)))
    out += "\n\nHANDLERS = {\n"
    out += "".join(f"    {n}: handle_{n:03},\n" for n in range(COUNT))
    return out + "}\n"


if __name__ == "__main__":
    with open("handlers.py", "w") as file:
        file.write(text())
