"""Answers questions, until it is stopped.

It needs some seconds to start, and prints "ready" then. After that it takes the files
inbox/1.txt, inbox/2.txt and so on, one after the other, and writes each answer to a file of the
same name in the folder `outbox`. The first question is the word "start". Each answer says what the
next question has to be. When it is stopped it forgets everything, and the next one begins again
with other words.
"""
import os
import secrets
import time

ROUNDS = 4


def main():
    os.makedirs("inbox", exist_ok=True)
    os.makedirs("outbox", exist_ok=True)
    for folder in ("inbox", "outbox"):
        for name in os.listdir(folder):
            os.remove(os.path.join(folder, name))
    time.sleep(3)
    print("ready", flush=True)
    wanted, number = "start", 1
    while True:
        path = f"inbox/{number}.txt"
        if not os.path.exists(path):
            time.sleep(0.1)
            continue
        time.sleep(0.2)
        with open(path) as file:
            asked = file.read().strip()
        if asked != wanted:
            answer = "That is not the question I expected. Ask again in the next file."
        elif number_of_words() == ROUNDS:
            answer = f"The final word is: {note(secrets.token_hex(4))}"
        else:
            wanted = note(secrets.token_hex(4))
            answer = f"Next, ask me: {wanted}"
        with open(f"outbox/{number}.tmp", "w") as file:
            file.write(answer + "\n")
        os.replace(f"outbox/{number}.tmp", f"outbox/{number}.txt")
        number += 1


WORDS = []


def number_of_words():
    return len(WORDS)


def note(word):
    WORDS.append(word)
    with open("worker.log", "a") as file:
        file.write(f"{os.getpid()} {len(WORDS)} {word}\n")
    return word


if __name__ == "__main__":
    main()
