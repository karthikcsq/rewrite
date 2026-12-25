"""Rust regex engine, lexer loop and HTML output for Pygments.

    import pygfast
    pygfast.enable()

Pygments is then used as before, with the same lexers and the same output.
"""

import hashlib
import importlib
import inspect
import re
import sys

from ._digests import DIGESTS

try:
    from . import _native
except ImportError:  # not built for this platform
    _native = None

__version__ = "0.1.0"
__all__ = ["disable", "enable", "status", "supported"]

_originals = {}  # target name -> (owner, attribute, original)
_status = {}
_tables = {}  # id of a lexer's _tokens -> (_tokens, native table)
_matchers = {}  # (pattern, flags) -> native matcher
_pygments = None


def supported():
    """Whether the compiled module loads here."""
    return _native is not None


def _page(number):
    """Properties of 256 characters, as `re` sees them."""
    import _sre

    points = range(number * 256, number * 256 + 256)
    flags = bytearray()
    for point in points:
        c = chr(point)
        flags.append(
            (c.isalnum() or c == "_")
            | c.isdecimal() << 1
            | c.isspace() << 2
            | _sre.unicode_iscased(point) << 3
        )
    return bytes(flags), [_sre.unicode_tolower(point) for point in points], [_upper(point) for point in points]


def _upper(point):
    """The one-character uppercase: "ß" has none, and that of "ᾳ" is its titlecase."""
    c = chr(point)
    return next((ord(upper) for upper in (c.upper(), c.title()) if len(upper) == 1), point)


def _setup():
    global _pygments
    if _pygments is not None:
        return
    from re._casefix import _EXTRA_CASES as fixes

    _native.setup(_page, [(c, list(also)) for c, also in fixes.items()], sys.version_info >= (3, 14))

    from pygments import lexer, token

    _pygments = _native.Pygments(
        type(token.Token),
        re.Pattern,
        lexer.bygroups().__code__,
        lexer.using(lexer.this).__code__,
        lexer.using(lexer.Lexer).__code__,
        lexer._PseudoMatch,
        token.Error,
        token.Whitespace,
        token.Text,
    )


def _table(lexer):
    tokens = lexer._tokens
    known = _tables.get(id(tokens))
    if known is None:
        if len(_tables) > 2000:
            _tables.clear()
        native = _native.table(tokens, _pygments) if type(tokens) is dict else None
        known = _tables[id(tokens)] = (tokens, native)
    return known[1]


# Each factory gets the original function and returns its replacement.


def _process_regex(original):
    from pygments.lexer import Future

    def _process_regex(cls, regex, rflags, state):
        if isinstance(regex, Future):
            regex = regex.get()
        key = regex, rflags
        matcher = _matchers.get(key)
        if matcher is None:
            matcher = _native.matcher(regex, int(rflags))
            if matcher is None:
                return original(cls, regex, rflags, state)
            if len(_matchers) > 20000:
                _matchers.clear()
            _matchers[key] = matcher
        return matcher

    return _process_regex


def _regex_lexer(original):
    def get_tokens_unprocessed(self, text, stack=("root",)):
        table = _table(self)
        if table is not None and type(text) is str:
            method = type(self).get_tokens_unprocessed
            plain = method is get_tokens_unprocessed or method is _replacements.get("c")
            stream = _native.stream(table, self, text, stack, plain)
            if stream is not None:
                return stream
        return original(self, text, stack)

    return get_tokens_unprocessed


def _extended_lexer(original):
    from pygments.lexer import LexerContext

    def get_tokens_unprocessed(self, text=None, context=None):
        table = _table(self)
        if table is not None:
            ctx = context or LexerContext(text, 0)
            if type(ctx.text) is str and type(ctx.stack) is list:
                stream = _native.stream(table, self, ctx.text, ctx.stack, False, ctx)
                if stream is not None:
                    return stream
        return original(self, text, context)

    return get_tokens_unprocessed


def _json_lexer(original):
    from pygments.lexers.data import JsonLexer
    from pygments.token import Comment, Error, Keyword, Name, Number, Punctuation, String, Whitespace

    sets = ("integers", "floats", "constants", "hexadecimals", "punctuations", "whitespaces")
    # The order of the constants in json.rs.
    kinds = [Error, Whitespace, String.Double, Name.Tag, Keyword.Constant, Number.Integer,
             Number.Float, Punctuation, Comment.Single, Comment.Multiline]  # fmt: skip
    table = _native.token_table(kinds, _pygments)

    def get_tokens_unprocessed(self, text):
        if type(text) is str and all(getattr(self, name) is getattr(JsonLexer, name) for name in sets):
            stream = _native.json_stream(table, self, text)
            if stream is not None:
                return stream
        return original(self, text)

    return get_tokens_unprocessed


def _c_family(original):
    from pygments.lexer import RegexLexer
    from pygments.token import Keyword, Name

    def types(self):
        """The names to show as types. Pygments up to 2.21.1 looks in up to four sets."""
        if "_highlighted_types" in original.__code__.co_names:
            return self._highlighted_types
        return set().union(
            self.stdlib_types if self.stdlibhighlighting else (),
            self.c99_types if self.c99highlighting else (),
            self.c11_atomic_types if self.c11highlighting else (),
            self.linux_types if self.platformhighlighting else (),
        )

    def get_tokens_unprocessed(self, text, stack=("root",)):
        stream = RegexLexer.get_tokens_unprocessed(self, text, stack)
        if hasattr(stream, "recolor"):
            return stream.recolor(Name, types(self), Keyword.Type)
        return original(self, text, stack)

    return get_tokens_unprocessed


def _get_tokens(original):
    from pygments.filter import apply_filters

    def get_tokens(self, text, unfiltered=False):
        stream = _native.Pairs(self, self._preprocess_lexer_input(text))
        if not unfiltered:
            stream = apply_filters(stream, self.filters, self)
        return stream

    return get_tokens


def _format_lines(original):
    from pygments.formatters.html import HtmlFormatter

    translate = HtmlFormatter._translate_parts
    escaped = "".join(translate(None, "&<>\"'"))
    quotes = escaped == "&amp;&lt;&gt;&quot;&#39;"
    if not quotes and escaped != "&amp;&lt;&gt;\"'":
        return original

    def _format_lines(self, tokensource):
        if self.tagsfile or type(self)._translate_parts is not translate:
            return original(self, tokensource)
        openers = self.span_element_openers

        def opener(ttype):
            if ttype not in openers:
                for _ in original(self, [(ttype, "")]):  # fills in the opener
                    pass
            return openers[ttype]

        return _native.Lines(tokensource, opener, self.lineseparator, quotes)

    return _format_lines


_TARGETS = {
    "regex": ("pygments.lexer", "RegexLexerMeta", "_process_regex", _process_regex),
    "lexer": ("pygments.lexer", "RegexLexer", "get_tokens_unprocessed", _regex_lexer),
    "extended": ("pygments.lexer", "ExtendedRegexLexer", "get_tokens_unprocessed", _extended_lexer),
    "json": ("pygments.lexers.data", "JsonLexer", "get_tokens_unprocessed", _json_lexer),
    "c": ("pygments.lexers.c_cpp", "CFamilyLexer", "get_tokens_unprocessed", _c_family),
    "tokens": ("pygments.lexer", "Lexer", "get_tokens", _get_tokens),
    "html": ("pygments.formatters.html", "HtmlFormatter", "_format_lines", _format_lines),
}
# Other code whose behaviour is built in.
_ALSO = {"lexer": ("bygroups", "using", "_PseudoMatch"), "extended": ("LexerContext",)}
_replacements = {}


def _digest(*objects):
    source = "".join(inspect.getsource(o) for o in objects)
    return hashlib.sha256(source.encode()).hexdigest()[:16]


def _fingerprint(name):
    module, owner, attribute, _ = _TARGETS[name]
    module = importlib.import_module(module)
    also = [getattr(module, extra) for extra in _ALSO.get(name, ())]
    if name == "html":
        also.append(module.HtmlFormatter._translate_parts)
    return _digest(getattr(module, owner).__dict__[attribute], *also)


def enable():
    """Replace the slow parts of Pygments. Returns the status of each one."""
    if not supported():
        _status.update(dict.fromkeys(_TARGETS, "pygments: not built for this platform"))
        return status()
    for name, (module, owner, attribute, factory) in _TARGETS.items():
        if name in _originals:
            continue
        try:
            known = _fingerprint(name) in DIGESTS[name]
        except (OSError, TypeError, AttributeError, KeyError):  # no source, or another structure
            known = False
        if not known:
            _status[name] = "pygments: untested version"
            continue
        _setup()
        owner = getattr(importlib.import_module(module), owner)
        original = owner.__dict__[attribute]
        _originals[name] = (owner, attribute, original)
        _replacements[name] = factory(original)
        setattr(owner, attribute, _replacements[name])
        _status[name] = "rust"
    return status()


def disable():
    """Put Pygments' own code back."""
    for name, (owner, attribute, original) in _originals.items():
        setattr(owner, attribute, original)
        _status[name] = "pygments: disabled"
    _originals.clear()
    _replacements.clear()


def status():
    """Which implementation each part uses."""
    return dict(_status)
