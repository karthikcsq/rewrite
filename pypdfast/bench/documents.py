"""Whole pypdf operations on whole files, with and without pypdfast.

    python bench/documents.py IMAGE WORKDIR PYPDF_RESOURCES [--json FILE]

Needs pdflatex. Each run opens the file afresh.
"""
import argparse
import json
import logging
import subprocess
import sys
import time
from pathlib import Path

sys.modules["cryptography"] = sys.modules["Crypto"] = None  # use pypdf's own RC4

import pypdf
from PIL import Image
from pypdf import PdfReader, PdfWriter
from pypdf.generic import DecodedStreamObject, NameObject, NumberObject

import pypdfast

logging.disable(logging.CRITICAL)


def build(image, work):
    work.mkdir(parents=True, exist_ok=True)
    image = Image.open(image).convert("RGB")
    image.save(work / "photo.png")
    (work / "photo.tex").write_text(
        r"\documentclass{article}\usepackage{graphicx}\begin{document}"
        r"\includegraphics[width=\textwidth]{photo.png}\end{document}"
    )
    subprocess.run(["pdflatex", "-interaction=batchmode", "photo.tex"], cwd=work, check=True, stdout=subprocess.DEVNULL)

    from pypdf._codecs._codecs import LzwCodec

    grey = image.convert("L")
    writer = PdfWriter()
    page = writer.add_blank_page(612, 792)
    stream = DecodedStreamObject()
    stream.set_data(LzwCodec().encode(grey.tobytes()))
    for key, value in {"Type": "XObject", "Subtype": "Image", "ColorSpace": "DeviceGray", "Filter": "LZWDecode"}.items():
        stream[NameObject("/" + key)] = NameObject("/" + value)
    for key, value in {"Width": grey.width, "Height": grey.height, "BitsPerComponent": 8}.items():
        stream[NameObject("/" + key)] = NumberObject(value)
    resources = pypdf.generic.DictionaryObject()
    resources[NameObject("/XObject")] = pypdf.generic.DictionaryObject(
        {NameObject("/Im0"): writer._add_object(stream)}
    )
    page[NameObject("/Resources")] = resources
    writer.write(work / "lzw.pdf")

    writer = PdfWriter(clone_from=work / "photo.pdf")
    writer.encrypt("secret", algorithm="RC4-128")
    writer.write(work / "encrypted.pdf")


def image_of(path):
    reader = PdfReader(path)
    if reader.is_encrypted:
        reader.decrypt("secret")
    return reader.pages[0].images[0].image.tobytes()


def pixels_of(path):
    """The decoded stream, without the PNG file pypdf's image API also makes."""
    page = PdfReader(path).pages[0]
    return next(iter(page["/Resources"]["/XObject"].values())).get_object().get_data()


def text_of(folder):
    out = []
    for path in sorted(folder.glob("*.pdf")):
        try:
            out += [page.extract_text() for page in PdfReader(path).pages]
        except Exception as error:
            out.append(repr(error))
    return out


def best(function, *args):
    times = []
    for _ in range(5):
        t = time.perf_counter()
        result = function(*args)
        times.append(time.perf_counter() - t)
    return min(times), result


parser = argparse.ArgumentParser()
parser.add_argument("image", type=Path)
parser.add_argument("work", type=Path)
parser.add_argument("resources", type=Path)
parser.add_argument("--json")
options = parser.parse_args()
build(options.image, options.work)
decode = PdfReader(options.work / "photo.pdf").pages[0]["/Resources"]["/XObject"]
print({k: v.get_object().get("/DecodeParms") for k, v in decode.items()})
results = []
for label, function, argument in (
    ("Read a PNG photo's pixels (get_data)", pixels_of, options.work / "photo.pdf"),
    ("Extract a PNG photo from a LaTeX PDF", image_of, options.work / "photo.pdf"),
    ("Same PDF, RC4 encrypted", image_of, options.work / "encrypted.pdf"),
    ("Extract an LZW image", image_of, options.work / "lzw.pdf"),
    ("Text of pypdf's sample PDFs", text_of, options.resources),
):
    pypdfast.disable()
    slow, expected = best(function, argument)
    pypdfast.enable()
    fast, actual = best(function, argument)
    assert expected == actual, label
    results.append({"case": label, "pypdf_s": slow, "pypdfast_s": fast})
    print(f"{label:40}{slow * 1e3:10.0f} ms{fast * 1e3:9.1f} ms{slow / fast:8.1f}x")
if options.json:
    Path(options.json).write_text(json.dumps(results, indent=1))
