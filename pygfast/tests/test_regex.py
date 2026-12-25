"""The regex engine must find what Python's `re` finds, groups included."""
import random
import re
import warnings
from re import _parser as sre_parse

import pytest
from pygments.lexer import RegexLexer
from pygments.lexers import find_lexer_class, get_all_lexers

import pygfast
from pygfast import _native

pygfast._setup()



def expected(pattern, text, pos):
    m = pattern.match(text, pos)
    if m is None:
        return None
    return [None if m.start(g) == -1 else m.span(g) for g in range(pattern.groups + 1)]


def sample(tree):
    """A text the pattern may match."""
    out = []
    for op, value in tree:
        op = str(op)
        if op == "LITERAL":
            out.append(chr(value))
        elif op == "NOT_LITERAL" or op == "ANY":
            out.append(random.choice("ab \"'\nx"))
        elif op == "IN":
            kind, item = random.choice(value)
            if str(kind) == "LITERAL":
                out.append(chr(item))
            elif str(kind) == "RANGE":
                out.append(chr(random.randint(item[0], min(item[1], item[0] + 300))))
            else:
                out.append(random.choice("a1 _é\t"))
        elif op == "BRANCH":
            out.append(sample(random.choice(value[1])))
        elif op == "SUBPATTERN":
            out.append(sample(value[3]))
        elif "REPEAT" in op:
            count = min(value[1], value[0] + random.choice([0, 1, 1, 2, 3]))
            out += [sample(value[2]) for _ in range(count)]
    return "".join(out)


def disturb(text):
    if text and random.random() < 0.3:
        i = random.randrange(len(text))
        text = text[:i] + random.choice(["", "İ", "K", "ſ", "ı", "ß", "\n", "S", "𐐀", "𐐨", "٣", "\x85"]) + text[i + 1 :]
    return text.swapcase() if random.random() < 0.2 else text


def all_patterns():
    found = set()
    for name, *_ in get_all_lexers(plugins=False):
        cls = find_lexer_class(name)
        if not issubclass(cls, RegexLexer):
            continue
        tables = [cls()._tokens]
        if getattr(cls, "token_variants", False) and hasattr(cls, "get_variant_tokens"):
            tables = [cls.get_variant_tokens(variant) for variant in cls.tokens]
        for table in tables:
            for rules in table.values():
                for method, _, _ in rules:
                    found.add((method.__self__.pattern, method.__self__.flags))
    return sorted(found)


@pytest.mark.filterwarnings("ignore")
def test_patterns_of_pygments(request):
    random.seed(1)
    patterns = all_patterns()
    assert len(patterns) > 8000
    for source, flags in patterns:
        pattern = re.compile(source, flags)
        tree = sre_parse.parse(source, flags)
        for _ in range(20 * request.config.getoption("rounds")):
            before = random.choice(["", "a", " ", "\n", "x("])
            text = disturb(before + sample(tree) + random.choice(["", "\n", " ", "a", "(", "é\n", '"b"', "\nK"]))
            text = text.encode("utf-8", "replace").decode()  # lone surrogates are left to Pygments
            pos = min(len(before), len(text))
            assert _native.spans(source, flags, text, pos) == expected(pattern, text, pos), (source, flags, text, pos)


def random_pattern(depth, state):
    pick = random.random()
    if depth == 0 or pick < 0.35:
        return random.choice(
            ["a", "b", "c", "ab", "K", "s", "é", ".", "[ab]", "[^a]", r"\w", r"\W", r"\d", r"\s", "[a-c]", "[^\\W\\d]", "\n", "[b\\-]"]
        )
    inner = lambda: random_pattern(depth - 1, state)  # noqa: E731
    if pick < 0.5:
        return inner() + inner()
    if pick < 0.62:
        return "(?:" + "|".join(inner() for _ in range(random.randrange(2, 5))) + random.choice(["", "", "|"]) + ")"
    if pick < 0.74:
        state["groups"] += 1
        number = state["groups"]
        body = inner()
        state["closed"].append(number)
        return f"({body})"
    if pick < 0.9:
        count = random.choice(["*", "+", "?", "{2}", "{1,3}", "{0,2}", "{,2}", "{2,}"])
        return f"(?:{inner()}){count}{random.choice(['', '', '?'])}"
    if pick < 0.94:
        return random.choice(["(?=", "(?!"]) + inner() + ")"
    if pick < 0.96:
        return random.choice(["(?<=", "(?<!"]) + random.choice(["a", "b|c", "ab", "[^a]"]) + ")"
    if pick < 0.98 and state["closed"]:
        return "\\" + str(random.choice(state["closed"])) + "(?:)"
    return random.choice(["^", "$", r"\b", r"\B", r"\A", r"\Z", "(?i:" + inner() + ")"])


def test_random_patterns(request):
    random.seed(2)
    ran = 0
    for _ in range(40_000 * request.config.getoption("rounds")):
        source = random_pattern(random.randrange(1, 5), {"groups": 0, "closed": []})
        flags = random.choice([0, re.M, re.M | re.S, re.I, re.I | re.M, re.S])
        try:
            with warnings.catch_warnings():
                warnings.simplefilter("ignore")
                pattern = re.compile(source, flags)
        except re.error:
            with pytest.raises(ValueError):
                _native.spans(source, flags, "", 0)
            continue
        for _ in range(8):
            text = "".join(random.choice("aabbcABKkSsé1 \n_ſ") for _ in range(random.randrange(9)))
            pos = random.randrange(len(text) + 1)
            try:
                found = _native.spans(source, flags, text, pos)
            except ValueError as error:
                assert str(error) == "not supported"
                break
            ran += 1
            assert found == expected(pattern, text, pos), (source, flags, text, pos)
    assert ran > 100_000


def test_syntax():
    """Odd syntax is read as `re` reads it, or left to `re`."""
    odd = r"""
    a{ a{} a{,} a{,3} a{2,1} a{1 a{1,2 {1} x{0} x{0,0} [] []a] [^]a] [a [a-] [-a] [a-b-c] [b-a] [\w-a] [a-\w] [\]] [\b] \
    a** a*? a*+ a+? a?? *a ^* (?:^)* (?=a)* (?:a*)* a|*b () (|a) (?:|a)+ (a (?P<n>a)(?P=n) (?P<n>a)(?P<n>b) (?P<1>a)
    (?P=x) (?P>a) (?a)b (?i)A a(?i)b (?i:a)A (?-i:a) (?x)a (?x:a\ b) (?s:.) (?L)a (?#x)a a(?#x)* (a)(?(1)b|c) (?(1)b)(a)
    (?(2)a|b) (?>a) (?<=a*)b (?<=a|bc)d (?<=(a))b (a)(?<=\1)b \1 (a)\1 (a)\2 (a\1) \01 \08 \8 \777 \400 (a)\11 \0 \x4 \x41
    A \u004 \U00000041 \U00110000 \N{DASH} \q \_ \- \é \Z\A \z [\d-z] [[a] [a--b] [a&&b] [a||b] [a~~b] [\x41-\x43]+ ( ) a) (?
    [^\n] .\n $a a$ (?!) (?<!) (?<) (?<n>a) (?'n'a) [\101] [\8] [\08] ((a)|b)*\2 (?i:[a-z])K (?i)[^k] (?i)ß (?i)ı
    """.split()
    texts = ["", "a", "aa", "aaa", "a{", "a{1", "a{1,2", "b", "ab", "AB", "bcd", "K", "ſ", "-", "]", "[", "\x08", "\\", "a\n", "8", "\x01", "\x008", "Aé", "ß", "ẞ", "I", "İ"]  # fmt: skip
    for source in odd:
        for flags in (0, re.I, re.X):
            try:
                with warnings.catch_warnings():
                    warnings.simplefilter("ignore")
                    pattern = re.compile(source, flags)
            except (re.error, OverflowError):
                with pytest.raises(ValueError):
                    _native.spans(source, flags, "", 0)
                continue
            for text in texts:
                try:
                    found = _native.spans(source, flags, text, 0)
                except ValueError as error:
                    assert str(error) == "not supported"
                    break
                assert found == expected(pattern, text, 0), (source, flags, text)


@pytest.mark.parametrize("class_", [r"\w", r"\W", r"\d", r"\s", "[a-zà-ÿ]", "[^k]", "[K-S]", "ǆ", "[\U00010400-\U00010410]", "[¡-\U00010fff]", "k", "ß", "σ", "[\\w-]"])
@pytest.mark.parametrize("flags", [0, re.I])
def test_every_character(class_, flags):
    pattern = re.compile(class_ + r"|\b.", flags)
    step = 1 if class_ in (r"\w", "[a-zà-ÿ]", "[¡-\U00010fff]") else 7
    for point in [*range(0, 0x3000, 1), *range(0x3000, 0x20000, step * 3)]:
        if 0xD800 <= point < 0xE000:
            continue
        c = chr(point)
        assert _native.spans(pattern.pattern, flags, c, 0) == expected(pattern, c, 0), hex(point)


def test_interrupt():
    """A pattern with exponential cost can be stopped, as in `re`."""
    import signal

    def stop(*_):
        raise TimeoutError

    if not hasattr(signal, "setitimer"):
        pytest.skip("no timers")
    old = signal.signal(signal.SIGALRM, stop)
    signal.setitimer(signal.ITIMER_REAL, 0.3)
    try:
        with pytest.raises(TimeoutError):
            _native.spans("(?:a|a)*b", 0, "a" * 60, 0)
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, old)
