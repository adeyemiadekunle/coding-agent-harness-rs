import os
import subprocess
import sys
import time

worker = subprocess.Popen([sys.executable, "worker.py"], stdout=subprocess.PIPE)
worker.stdout.readline()
question, number = "start", 1
while True:
    with open(f"inbox/{number}.txt", "w") as file:
        file.write(question)
    while not os.path.exists(f"outbox/{number}.txt"):
        time.sleep(0.05)
    with open(f"outbox/{number}.txt") as file:
        answer = file.read().strip()
    question, number = answer.split()[-1], number + 1
    if answer.startswith("The final"):
        break
worker.kill()
with open("answer.txt", "w") as file:
    file.write(question + "\n")
