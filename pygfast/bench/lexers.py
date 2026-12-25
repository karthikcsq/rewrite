"""Time Pygments with and without pygfast.

    python bench/lexers.py EXAMPLES     # tests/examplefiles of a Pygments checkout

Checks on every file that both give the same HTML.
"""
import inspect
import sys
import time
from pathlib import Path
from statistics import geometric_mean, median

import pygments
from pygments import highlight
from pygments.formatters import HtmlFormatter
from pygments.lexers import find_lexer_class, get_all_lexers

import pygfast

SHOWN = "python c cpp java ruby rust bash json html yaml delphi inform7".split()


def best(function, seconds=0.15):
    """Best time in ms, and the result."""
    shortest, end = float("inf"), time.perf_counter() + seconds
    while True:
        start = time.perf_counter()
        result = function()
        now = time.perf_counter()
        shortest = min(shortest, now - start)
        if now > end:
            return shortest * 1000, result


def main():
    names = {alias: name for name, aliases, *_ in get_all_lexers(plugins=False) for alias in aliases}
    ratios, totals, rows = {}, [0, 0], {}
    formatter = HtmlFormatter()
    print(f"Pygments {pygments.__version__}, Python {sys.version.split()[0]}")
    print(f"HtmlFormatter(), not replaced and not in the times below: {best(HtmlFormatter)[0]:.2f} ms")
    for folder in sorted(Path(sys.argv[1]).iterdir()):
        if folder.name not in names:
            continue
        lexer = find_lexer_class(names[folder.name])
        files = [f for f in sorted(folder.iterdir()) if f.is_file() and f.suffix != ".output"]
        texts = [f.read_text(encoding="utf-8", errors="replace") for f in files]
        if not texts:
            continue
        if folder.name == "python":
            texts = [Path(inspect.__file__).read_text(encoding="utf-8")]
        run = lambda: [highlight(text, lexer(), formatter) for text in texts]  # noqa: E731
        pygfast.disable()
        slow, expected = best(run)
        assert set(pygfast.enable().values()) == {"rust"}, pygfast.status()
        fast, found = best(run)
        assert found == expected, folder.name
        ratios[folder.name] = slow / fast
        totals[0] += slow
        totals[1] += fast
        rows[folder.name] = f"{folder.name:<10}{sum(map(len, texts)) / 1000:6.0f} KB{slow:9.2f} ms{fast:8.2f} ms{slow / fast:7.1f}x"
    for name in SHOWN:
        if name in rows:
            print(rows[name])
    values = list(ratios.values())
    print(f"{len(values)} lexers: all files {totals[0]:.0f} ms, {totals[1]:.0f} ms, {totals[0] / totals[1]:.1f}x")
    print(f"median {median(values):.1f}x, geometric mean {geometric_mean(values):.1f}x")
    print("slower than Pygments:", ", ".join(f"{n} {r:.2f}x" for n, r in ratios.items() if r < 1) or "none")


if __name__ == "__main__":
    main()
