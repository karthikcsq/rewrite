"""Print pypdfast/_digests.py for the given pypdf checkouts or --target installs.

    python tests/fingerprint.py LABEL=DIR ... > pypdfast/_digests.py
"""
import ast
import hashlib
import sys
from pathlib import Path

CLASSES = {
    "FlateDecode": "filters.py",
    "Predictor": "_codecs/_predictors.py",
    "LzwCodec": "_codecs/_codecs.py",
    "RunLengthDecode": "filters.py",
    "ASCII85Decode": "filters.py",
    "CryptRC4": "_crypt_providers/_fallback.py",
}

found = {name: {} for name in CLASSES}
for argument in sys.argv[1:]:
    label, directory = argument.split("=", 1)
    for name, file in CLASSES.items():
        path = Path(directory) / "pypdf" / file
        if not path.exists():
            continue
        source = path.read_text()
        lines = source.splitlines(keepends=True)
        for node in ast.parse(source).body:
            if isinstance(node, ast.ClassDef) and node.name == name:
                block = "".join(lines[node.lineno - 1 : node.end_lineno])
                digest = hashlib.sha256(block.encode()).hexdigest()[:16]
                found[name].setdefault(digest, []).append(label)

print('"""Source fingerprints of the pypdf classes the kernels were tested against."""\n')
print("DIGESTS = {")
for name, digests in found.items():
    print(f'    "{name}": {{')
    for digest, labels in digests.items():
        span = labels[0] if len(labels) == 1 else f"{labels[0]} to {labels[-1]}"
        print(f'        "{digest}",  # {span}')
    print("    },")
print("}")
