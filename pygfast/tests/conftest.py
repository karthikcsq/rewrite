import pygfast

assert pygfast.supported(), "the compiled module is missing"


def pytest_addoption(parser):
    parser.addoption("--rounds", type=int, default=1, help="repeat the random tests this many times over")
    parser.addoption("--examples", help="with =: tests/examplefiles of a Pygments checkout, to test lexers on")
