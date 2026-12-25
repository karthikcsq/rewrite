"""Lexers and the HTML formatter must give what Pygments gives."""
import itertools
import random
from functools import partial
from pathlib import Path

import pytest
from pygments import highlight
from pygments.filters import VisibleWhitespaceFilter
from pygments.formatters import HtmlFormatter, Terminal256Formatter
from pygments.lexer import (
    DelegatingLexer, ExtendedRegexLexer, LexerContext, RegexLexer, bygroups, default, include, this, using, words,
)  # fmt: skip
from pygments.lexers import (
    CLexer, CppLexer, HtmlLexer, JsonLdLexer, JsonLexer, PythonLexer, RubyLexer, YamlLexer, find_lexer_class, get_all_lexers,
)  # fmt: skip
from pygments.token import Comment, Error, Keyword, Name, Number, Operator, String, Text, Token, Whitespace

import pygfast


@pytest.fixture(autouse=True)
def seed():
    random.seed(3)
    yield
    pygfast.disable()


def outcome(function):
    try:
        return "value", function()
    except Exception as error:
        return type(error).__name__, str(error)


def same(function, cases=((),)):
    """`function` gives the same for each of the cases, which are its arguments."""
    pygfast.disable()
    expected = [outcome(partial(function, *case)) for case in cases]
    status = pygfast.enable()
    assert set(status.values()) == {"rust"}, status
    for case, value in zip(cases, expected):
        assert outcome(partial(function, *case)) == value, case


def test_everything_replaced_and_restored():
    before = RegexLexer.get_tokens_unprocessed
    assert set(pygfast.enable().values()) == {"rust"}, pygfast.status()
    assert RegexLexer.get_tokens_unprocessed is not before
    assert type(PythonLexer().get_tokens_unprocessed("a")).__module__ == "pygfast._native"
    pygfast.disable()
    assert RegexLexer.get_tokens_unprocessed is before


SNIPPETS = [
    "", "\n", " ", "x", "def f(x):\n\treturn 'a\\n' # é\n", "<a href='x'>&amp;<script>var a = /b/;</script>\r\n",
    '{"a": [1, 2.5e3, true, null], "b\\u00e9": "x" /* c */}', "a: b\n  - [c, 'd']\n--- |\n  text\n",
    "int main() { size_t x = 0x1F; }\n#include <a>\n", "$x = <<<EOT\n $y {$z}\nEOT;\n", "\x00\x0b\x1c\ud800\U0001f600",
    "x = <<~A + <<-'B'\n  a #{1 + 1}\nA\n b\nB\n", "%%%\n===\n|a|b|\n```python\nx=1\n```\n", "'\"`" * 9 + "\n" * 5,
]  # fmt: skip


@pytest.mark.parametrize("name", sorted(name for name, *_ in get_all_lexers(plugins=False)))
def test_every_lexer(name, request):
    cls = find_lexer_class(name)
    texts = SNIPPETS + ["".join(random.sample("".join(SNIPPETS), 60)) for _ in range(3)]
    folder = request.config.getoption("examples")
    if folder:
        files = sorted(f for f in Path(folder).glob("*/*") if f.is_file() and f.suffix != ".output")
        own = [f for f in files if f.parent.name in cls.aliases]
        for file in own + random.sample(files, 5):
            text = file.read_text(errors="replace")[:30000]
            start = random.randrange(len(text) + 1)
            texts += [text, text[start : start + 2000]]
    same(lambda text: list(cls().get_tokens_unprocessed(text)), [(text,) for text in texts])
    same(lambda text: highlight(text, cls(), HtmlFormatter()), [(text,) for text in texts])


@pytest.mark.parametrize("text", SNIPPETS)
def test_html_options(text):
    flags = ["nowrap", "noclasses", "wrapcode", "debug_token_types", "full"]
    cases = []
    for lexer, picked in itertools.product((PythonLexer, HtmlLexer, YamlLexer), itertools.product([0, 1], repeat=5)):
        options = {flag: bool(on) for flag, on in zip(flags, picked)}
        options["linenos"] = random.choice([False, "inline", "table"])
        options["lineseparator"] = random.choice(["\n", "<br>\n"])
        options["hl_lines"] = random.choice([[], [1, 3]])
        options["lineanchors"] = random.choice(["", "L"])
        cases.append((lexer, options))
    same(lambda lexer, options: highlight(text, lexer(), HtmlFormatter(**options)), cases)


def test_html_from_other_tokens():
    pieces = ["", "a", "\n", "a\nb", "\n\n", "<&>\"'", "a\n", "\nb", "\udc80"]
    kinds = [Token, Text, Name, Name.Foo, Keyword, Error]
    cases = [
        ([(random.choice(kinds), random.choice(pieces)) for _ in range(random.randrange(7))], random.choice(["", "x-"]))
        for _ in range(20_000)
    ]
    same(lambda tokens, prefix: list(HtmlFormatter(classprefix=prefix)._format_lines(iter(tokens))), cases)
    same(lambda: list(HtmlFormatter()._format_lines([(Name,)])) and None)


def test_filters_and_other_formatters():
    text = "".join(SNIPPETS[4:7])
    for lexer in (PythonLexer, CLexer, JsonLexer):

        def run():
            instance = lexer()
            instance.add_filter(VisibleWhitespaceFilter(spaces=True))
            return highlight(text, instance, HtmlFormatter()), highlight(text, lexer(), Terminal256Formatter())

        same(run)


def test_c_options():
    text = "size_t a; int8_t b; _Atomic c; atomic_int d; pid_t e; clockid_t f; name g;\n#if 0\nsize_t\n#endif\n"
    flags = ["stdlibhighlighting", "c99highlighting", "c11highlighting", "platformhighlighting"]
    cases = [(cls, dict(zip(flags, picked))) for cls in (CLexer, CppLexer) for picked in itertools.product([False, True], repeat=4)]  # fmt: skip
    same(lambda cls, options: list(cls(**options).get_tokens(text)), cases)


def test_json():
    pieces = list('"\\u/*:,{}[]tfnrue019.eE+- \n\t\r"a') + ['"a"', '"b": ', "/*", "*/", "//", "\\u12", "true", "1.5", "é", "\U0001f600"]  # fmt: skip
    texts = ["".join(random.choice(pieces) for _ in range(random.randrange(14))) for _ in range(50_000)]
    for cls in (JsonLexer, JsonLdLexer):
        same(lambda text: list(cls().get_tokens_unprocessed(text)), [(text,) for text in texts])


class Custom(RegexLexer):
    """What a plugin may do."""

    name = "Custom"

    def letters(self, match, ctx=None):
        for i, c in enumerate(match.group()):
            yield match.start() + i, Name if c < "m" else Name.Class, c

    def groups_of(self, match):
        yield match.start(), Token, repr(
            (match.groups(), match.group(1, "end"), match.span("end"), match["end"], match.end(1), match.groupdict(),
             match.lastgroup, match.pos, match.string == self.whole, match.expand(r"\1!"), match.re.pattern, bool(match))
        )  # fmt: skip

    def nothing(self, match):
        return []

    def fails(self, match):
        yield match.start(), Token, "before"
        raise RuntimeError(match.group())

    tokens = {
        "root": [
            include("common"),
            (r"(<)(\w*)(>)", bygroups(Operator, using(this, state="inner"), None)),
            (r"(\[)([^]]*)(\])?", bygroups(Operator, using(PythonLexer), Operator)),
            (r"(\{)(\w*)\}", bygroups(None, using(this, state=("root", "inner"), stripnl=False))),
            (r"\w\}\{*", using(PythonLexer)),
            (r"(~)(\w+)", bygroups(letters, letters)),
            (r"%(\w)?(?P<end>\d)", groups_of),
            (r"@\w*", nothing),
            (r"!!", fails),
            (r"\(", Operator, ("inner", "#push", "deep")),
            (words(("one", "two", "three"), suffix=r"\b"), Keyword),
            (r"[a-z]+", letters),
            (r"(?=\$)", Text, "money"),
        ],
        "common": [(r"\s+", Whitespace), (r"#.*?$", Comment)],
        "inner": [(r"\)", Operator, "#pop"), (r"\d+", Number), (r"&", Text, "#push"), (r"[a-c]+", Name), default("#pop")],
        "deep": [(r"\d", Number.Integer, "#pop:2"), (r"\w", String, ("#pop", "inner")), default("#pop")],
        "money": [(r"\$\d+", Number, "#pop:9"), (r"\$", Error, "#pop")],
    }


class CustomContext(ExtendedRegexLexer):
    name = "CustomContext"

    def jump(self, match, ctx):
        yield match.start(), Name, match.group()
        ctx.pos = match.end()
        if match.group() == "ab":
            ctx.stack.append("deep")
        elif match.group() == "c" and ctx.pos < ctx.end:
            ctx.end -= 1

    tokens = {
        "root": [
            (r"[abc]+", jump), (r"(\d)(x*)", bygroups(Number, using(Custom))), (r"(<)(\w*)", bygroups(Operator, jump)),
            (r"\(", Operator, "deep"), (r" +$", Error), (r" ", Whitespace),
        ],
        "deep": [(r"\)", Operator, "#pop"), (r"[abc]", jump, "#push"), (r"\d+\b", Number, "#pop:5"), default("#pop")],
    }  # fmt: skip


class Wrapped(DelegatingLexer):
    name = "Wrapped"

    def __init__(self, **options):
        super().__init__(HtmlLexer, Custom, Token, **options)


@pytest.mark.parametrize("cls", [Custom, CustomContext, Wrapped])
def test_custom_lexers(cls):
    pieces = list("ab1 \n<>(){}[]~%@#&$cmz") + ["one", "two", "ab", "<abc1>", "{a1}", "%a1", "!!", "(a", "$12", "é", "K", "\n\n"]  # fmt: skip

    def run(text):
        Custom.whole = text
        found = []
        try:
            for item in cls().get_tokens_unprocessed(text):
                found.append(item)
        except RuntimeError as error:
            found.append(repr(error))
        return found

    same(run, [("".join(random.choice(pieces) for _ in range(random.randrange(16))),) for _ in range(20_000)])


def test_given_stack_and_context():
    def run(text, *states):
        ctx = LexerContext(text, 1, list(states), 6)
        found = list(CustomContext().get_tokens_unprocessed(context=ctx))
        return found, ctx.pos, ctx.end, ctx.stack

    for text in ("ab(c1 (ab) cc", "((((((((", " 1xx<ab  "):
        same(lambda: list(Custom().get_tokens_unprocessed(text, ("root", "inner"))))
        same(lambda: list(Custom().get_tokens_unprocessed(text, ("root", "missing"))))
        same(lambda: run(text, "root"))
        same(lambda: run(text, "root", "deep"))
    same(lambda: list(Custom().get_tokens(b"one \xc3\xa9")))


class Nested(RegexLexer):
    name = "Nested"
    tokens = {
        "root": [(r"\((.*)\)", bygroups(using(this))), (r"\[(.*)\]", bygroups(using(this, ensurenl=False))), (r"\{.*\}", using(this))]
    }  # fmt: skip


def test_nesting():
    for n in (10, 100, 200):
        same(lambda: list(Nested().get_tokens_unprocessed("(" * n + "a" + ")" * n)))
        same(lambda: list(Nested().get_tokens_unprocessed("([" * (n // 2) + "a" + "])" * (n // 2))))
    pygfast.enable()
    for text in ("{}", "(" * 5000 + ")" * 5000, "[" * 5000 + "]" * 5000):
        with pytest.raises(RecursionError):
            list(Nested().get_tokens_unprocessed(text))


def test_streams_are_lazy():
    """Tokens before an exception still arrive, and an iterator ends once."""
    pygfast.enable()
    stream = Custom().get_tokens("one !!x")
    seen = []
    with pytest.raises(RuntimeError):
        for item in stream:
            seen.append(item)
    assert [value for _, value in seen] == ["one", " ", "before"]
    assert list(stream) == []


def test_threads():
    from concurrent.futures import ThreadPoolExecutor

    text = "".join(SNIPPETS[4:9]) * 20
    lexers = [PythonLexer, RubyLexer, YamlLexer, CLexer, JsonLexer] * 8
    run = lambda cls: highlight(text, cls(), HtmlFormatter())  # noqa: E731
    pygfast.disable()
    expected = [run(cls) for cls in lexers]
    pygfast.enable()
    with ThreadPoolExecutor(8) as pool:
        assert list(pool.map(run, lexers)) == expected
