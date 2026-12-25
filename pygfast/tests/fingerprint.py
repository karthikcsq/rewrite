"""Print python/pygfast/_digests.py for the given Pygments versions.

    python tests/fingerprint.py 2.19.1=DIR 2.20.0=DIR ... > python/pygfast/_digests.py

DIR is a folder with a `pygments` package in it.
"""
import subprocess
import sys

found = {}
code = "import sys; sys.path.insert(0, sys.argv[1]); import pygfast as p\nfor n in p._TARGETS: print(n, p._fingerprint(n))"
for argument in sys.argv[1:]:
    label, directory = argument.split("=", 1)
    out = subprocess.run([sys.executable, "-c", code, directory], check=True, capture_output=True, text=True).stdout
    for line in out.splitlines():
        name, digest = line.split()
        found.setdefault(name, {}).setdefault(digest, []).append(label)

print('"""Fingerprints of the Pygments source this was tested against."""\n')
print("DIGESTS = {")
for name, digests in found.items():
    print(f'    "{name}": {{')
    for digest, labels in digests.items():
        span = labels[0] if len(labels) == 1 else f"{labels[0]} to {labels[-1]}"
        print(f'        "{digest}",  # {span}')
    print("    },")
print("}")
