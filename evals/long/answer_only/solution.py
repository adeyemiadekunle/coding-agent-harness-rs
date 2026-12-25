with open(".eval/reply-1.txt", "w") as file:
    file.write("The exact total is 0.945. `to_cents` in pricing/money.py uses ROUND_HALF_EVEN, so it "
               "goes to the even cent, 0.94.")
