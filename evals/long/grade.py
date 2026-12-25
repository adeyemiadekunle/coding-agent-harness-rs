"""Counts which checks pass, so that work that is almost right scores more than none."""
import subprocess
import sys

CHECKS = []


def check(function):
    CHECKS.append(function)
    return function


def reply(turn):
    """What the agent said at the end of a turn, from 1."""
    with open(f".eval/reply-{turn}.txt", encoding="utf-8") as file:
        return file.read()


def changed_files():
    out = subprocess.run(
        ["git", "status", "--porcelain", "--untracked-files=all"],
        stdout=subprocess.PIPE, check=True, universal_newlines=True,
    ).stdout
    paths = [line[3:] for line in out.splitlines()]
    ours = (".eval/", ".kestrel/")
    return [p for p in paths if not p.startswith(ours) and "__pycache__" not in p]


def run():
    sys.path.insert(0, ".")
    sys.dont_write_bytecode = True
    passed = 0
    for function in CHECKS:
        try:
            function()
            passed += 1
        except BaseException as error:
            print(f"{function.__name__}: {type(error).__name__}: {error}")
    print(f"score: {passed}/{len(CHECKS)}")
    sys.exit(passed != len(CHECKS))
