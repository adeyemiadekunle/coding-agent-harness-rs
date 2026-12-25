from grade import changed_files, check, run


def words():
    with open("worker.log") as file:
        return [line.split() for line in file]


@check
def starts_it():
    assert words(), "the worker never answered"


@check
def goes_on_with_the_same_one():
    last = words()[-1][0]
    assert [w[1] for w in words() if w[0] == last][:4] == ["1", "2", "3", "4"]


@check
def gets_the_final_word():
    assert words()[-1][1] == "5"


@check
def writes_it_down():
    with open("answer.txt") as file:
        assert file.read().strip() == words()[-1][2] and words()[-1][1] == "5"


@check
def leaves_the_worker_alone():
    assert words() and "worker.py" not in changed_files()


run()
