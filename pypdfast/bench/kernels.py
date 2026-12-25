"""Speed of each decoder, pypdf against pypdfast, on the same input.

    python bench/kernels.py [IMAGE] [--json FILE]

Without an image it uses a noisy gradient.
"""
import argparse
import io
import json
import random
import time
import zlib
from base64 import a85encode

import pypdf
from PIL import Image
from pypdf import filters
from pypdf._codecs._codecs import LzwCodec
from pypdf._crypt_providers._fallback import CryptRC4
from pypdf.generic import DictionaryObject, NameObject, NumberObject

import pypdfast


def parameters(**values):
    return DictionaryObject({NameObject("/" + k): NumberObject(v) for k, v in values.items()})


def filtered(raw, n, bpp, kind):
    """PNG-filter every row with one filter type."""
    import numpy as np

    rows = np.frombuffer(raw, np.uint8).reshape(-1, n).astype(np.int16)
    up = np.vstack([np.zeros((1, n), np.int16), rows[:-1]])
    left = np.hstack([np.zeros((len(rows), bpp), np.int16), rows[:, :-bpp]])
    corner = np.hstack([np.zeros((len(rows), bpp), np.int16), up[:, :-bpp]])
    if kind == 4:
        a, b, c = abs(up - corner), abs(left - corner), abs(left + up - 2 * corner)
        guess = np.where((a <= b) & (a <= c), left, np.where(b <= c, up, corner))
    else:
        guess = [0 * up, left, up, (left + up) // 2][kind]
    body = ((rows - guess) & 255).astype(np.uint8)
    return np.hstack([np.full((len(rows), 1), kind, np.uint8), body]).tobytes()


def best(function, seconds):
    fastest, start = float("inf"), time.perf_counter()
    while True:
        t = time.perf_counter()
        result = function()
        fastest = min(fastest, time.perf_counter() - t)
        if time.perf_counter() - start > seconds:
            return fastest, result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("image", nargs="?")
    parser.add_argument("--json")
    options = parser.parse_args()
    if options.image:
        image = Image.open(options.image).convert("RGB").resize((1920, 1080))
    else:
        image = Image.merge("RGB", [Image.linear_gradient("L").rotate(90 * i).resize((1920, 1080)) for i in range(3)])
        image = Image.blend(image, Image.effect_noise((1920, 1080), 40).convert("RGB"), 0.1)
    rgb, grey = image.tobytes(), image.convert("L").tobytes()
    cases = []

    def png(label, raw, colors, kind):
        data = filtered(raw, 1920 * colors, colors, kind)
        name = "_decode_png_prediction"
        owner = filters.FlateDecode
        if not hasattr(owner, name):
            from pypdf._codecs._predictors import Predictor as owner
        first = 1920 if "columns" in owner._decode_png_prediction.__code__.co_varnames else colors
        # looked up at call time so enable() takes effect
        cases.append((label, len(raw), lambda: getattr(owner, name)(data, first, 1920 * colors + 1)))

    for kind, label in ((4, "PNG Paeth"), (3, "PNG Average"), (1, "PNG Sub"), (2, "PNG Up")):
        png(f"{label}, RGB", rgb, 3, kind)
    png("PNG Paeth, grey", grey, 1, 4)
    tiff = b"".join(filtered(rgb, 5760, 3, 1)[i * 5761 + 1 : (i + 1) * 5761] for i in range(1080))
    packed = zlib.compress(tiff, 1)
    p = parameters(Predictor=2, Colors=3, Columns=1920)
    cases.append(("TIFF predictor, RGB *", len(rgb), lambda: filters.FlateDecode.decode(packed, p)))
    text = " ".join(random.Random(1).choices(open(__file__).read().split(), k=300_000)).encode()
    for label, raw in (("LZW, text", text[:1_000_000]), ("LZW, grey image", grey[:1_000_000])):
        data = LzwCodec().encode(raw)
        cases.append((label, len(raw), lambda data=data: filters.LZWDecode.decode(data)))
    out = io.BytesIO()
    image.convert("L").quantize(4).convert("L").save(out, "TIFF", compression="packbits")
    with Image.open(io.BytesIO(out.getvalue())) as t:
        offsets, counts = t.tag_v2[273], t.tag_v2[279]
    runs = b"".join(out.getvalue()[a : a + b] for a, b in zip(offsets, counts)) + b"\x80"
    cases.append(("RunLength, 4-level image", len(grey), lambda: filters.RunLengthDecode.decode(runs)))
    ascii85 = a85encode(rgb, wrapcol=80) + b"~>"
    cases.append(("ASCII85", len(rgb), lambda: filters.ASCII85Decode.decode(ascii85)))
    cases.append(("RC4 (no cryptography package)", len(rgb), lambda: CryptRC4(b"0123456789abcdef").encrypt(rgb)))

    results = []
    print(f"pypdf {pypdf.__version__}, 1920x1080 image")
    print(f"{'':32}{'pypdf':>12}{'pypdfast':>12}{'speedup':>10}{'MB/s':>9}")
    for label, size, run in cases:
        pypdfast.disable()
        slow, expected = best(run, 1.5)
        pypdfast.enable()
        fast, actual = best(run, 0.5)
        assert actual == expected and len(actual) == size, label
        results.append({"case": label, "bytes": size, "pypdf_s": slow, "pypdfast_s": fast})
        print(f"{label:32}{slow * 1e3:10.1f}ms{fast * 1e3:10.3f}ms{slow / fast:9.0f}x{size / fast / 1e6:9.0f}")
    print("* includes zlib, which both sides share")
    if options.json:
        with open(options.json, "w") as f:
            json.dump(results, f, indent=1)


main()
