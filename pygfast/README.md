# pygfast

Rust regex engine, lexer loop and HTML output for [Pygments](https://github.com/pygments/pygments), the syntax highlighter behind Sphinx, Rich, IPython and pytest. The lexers themselves stay in Python, so all of them work, plugins included.

```python
import pygfast
pygfast.enable()

from pygments import highlight  # use it as before
```

`pygfast.status()` lists which parts are replaced. `pygfast.disable()` restores the originals.

Status: working prototype, December 2026. Not published. Start with `src/stream.rs`.

## Speed

Pygments 2.21.1, Python 3.12, one core of a Ryzen AI Max+ 395. `highlight()` to HTML, best times:

| Language | Text | Pygments | pygfast | |
|---|---:|---:|---:|---:|
| Rust | 24 KB | 12.0 ms | 0.46 ms | 26x |
| Python | 127 KB | 63.6 ms | 4.0 ms | 16x |
| JSON | 98 KB | 6.0 ms | 0.44 ms | 14x |
| C | 110 KB | 59.5 ms | 5.1 ms | 12x |
| Java | 21 KB | 6.5 ms | 0.56 ms | 12x |
| Bash | 79 KB | 19.4 ms | 1.7 ms | 12x |
| C++ | 87 KB | 40.5 ms | 4.1 ms | 10x |
| HTML | 47 KB | 9.1 ms | 1.2 ms | 7.7x |
| YAML | 5 KB | 1.6 ms | 0.89 ms | 1.8x |
| Delphi | 85 KB | 27.9 ms | 23.9 ms | 1.2x |
| Inform 7 | 2 KB | 5.0 ms | 5.8 ms | 0.9x |

Over the example files of 457 lexers the median is 8.5x, and the total goes from 1950 to 206 ms.

On GitHub's CI machines, one run each, so compare speedups within a column only:

| | ARM Linux | Apple silicon | Windows x86-64 | Linux x86-64 |
|---|---:|---:|---:|---:|
| Median | 9.4x | 8.9x | 9.7x | 10.9x |
| All files | 10.6x | 6.8x | 8.4x | 7.9x |
| Python | 19x | 17x | 21x | 18x |

What gains little or nothing:

- Lexers with a Python loop of their own, such as Delphi and RobotFramework, or a Python callback for most tokens, such as YAML.
- Inform 6 and 7, which build new rule tables for each lexer object. They are slower than before. So are the plain text lexers, by microseconds.
- Programs that spend their time elsewhere. A build of the CPython 3.13 docs takes 56 s either way: highlighting goes from 1.6 to 0.9 s of it. Rich printing 90 KB of Python goes from 106 to 73 ms, because Rich's own rendering remains.

`import pygfast` and `enable()` take about 16 ms together, so a program that highlights one small snippet loses time.

## Same results

Tokens, HTML and the type of exceptions match Pygments. Whatever the Rust code does not cover goes to Pygments' own code: regex syntax the parser does not know, text with lone surrogates, ctags links. A part is replaced only if the source of its Pygments function matches a fingerprint in `_digests.py`, so an unknown version runs unmodified.

- `tests/test_same.py` compares both for every lexer on snippets, shuffled text and Pygments' example files. It also covers HTML options, JSON, and lexers written to use each feature a plugin can.
- `tests/test_regex.py` compares the regex engine to `re`, groups included, on every pattern in Pygments' regex lexers and 40,000 random ones.
- Both pass on x86-64 Linux with Pygments 2.17.2, 2.18.0, 2.19.0 to 2.19.2, 2.20.0, 2.21.0, 2.21.1 and master at `441cdc1`, and with Python 3.11, 3.12, 3.13 and 3.14. On ARM Linux, macOS (Apple silicon) and Windows (x86-64) both pass with 2.21.1 and Python 3.12. Before 2.20 the Devicetree and Luau lexers were left out, because Pygments' own code does not finish on some of the texts.
- Pygments' own tests on master give the same 5,791 passes with pygfast enabled.
- The CPython docs come out the same on all 553 pages.

Two limits differ. Lexers nested more than 500 deep raise `RecursionError`; Pygments raises it earlier. Replacing a lexer's `_tokens` in place after its first use has no effect.

Python 3.10 is not supported: its `re` reports wrong group positions for some patterns, which 3.11 fixed. The wheel does not cover free-threaded builds.

## How it works

Pygments spends its time calling `re` once per rule at each position, in Python, and most rules fail. pygfast compiles a lexer's table on first use:

- `src/parse.rs` and `src/program.rs` are a backtracking matcher for Python's regex syntax. It has to backtrack in the same order as `re` to find the same match, so the `regex` crate would not do. Character properties are read from the running Python, so Unicode versions agree.
- `src/table.rs` keeps, for each state and next character, the rules that can match there. On `inspect.py` the Python lexer tries 34 rules per token in Pygments and 7 here. The Rust and HTML lexers try 1.6 here.
- `src/stream.rs` is the loop. A lexer inside a lexer runs without Python. Python callbacks get a match object that behaves as `re.Match`.
- `src/html.rs` reads the token stream directly, so tokens on the way to HTML never become Python objects.

A pattern that backtracks exponentially in `re` can do so here too. Ctrl-C stops it.

One wheel per platform serves CPython 3.11 and later (abi3).

## Prior art

Checked December 2026 on GitHub, PyPI and the web. [pygments-rust](https://github.com/John-Cusack/pygments-rust) ports HTML escaping and `regex_opt`, keeps lexing in Python, and reports 1.00x on lexing. [syntect](https://github.com/trishume/syntect) and tree-sitter are fast highlighters with grammars and output of their own.

## Commands

Needs Rust 1.89 or later and a Python environment.

```sh
pip install "maturin>=1.9,<2" pytest pygments==2.21.1
git clone --depth 1 -b 2.21.1 https://github.com/pygments/pygments PYGMENTS
maturin develop --release
python -m pytest tests --examples=PYGMENTS/tests/examplefiles   # about 2 minutes
python bench/lexers.py PYGMENTS/tests/examplefiles
python tests/fingerprint.py 2.21.1=DIR ...                      # after testing a new version
gh workflow run pygfast                                         # all four platforms
```
