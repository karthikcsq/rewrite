# pypdfast

Rust stream decoders for [pypdf](https://github.com/py-pdf/pypdf), which decodes PDF streams one byte at a time in Python.

```python
import pypdfast
pypdfast.enable()

from pypdf import PdfReader  # use it as before
```

`pypdfast.status()` lists which decoders are replaced. `pypdfast.disable()` restores the originals.

Status: working prototype, December 2026. Not published. Start with `src/lib.rs`.

## Speed

pypdf 7.4.2, Python 3.12, one core of a Ryzen AI Max+ 395. Whole operations, best of 5:

| Operation | pypdf | pypdfast | |
|---|---:|---:|---:|
| Extract an LZW image, 2880x1800 grey | 408 ms | 5.7 ms | 72x |
| Read the pixels of a PNG photo in a pdfLaTeX PDF, 2880x1800 | 1416 ms | 25.7 ms | 55x |
| Extract that photo with `page.images` | 1712 ms | 327 ms | 5.2x |
| Same, RC4 encrypted, no `cryptography` package | 1806 ms | 329 ms | 5.5x |
| Extract the text of pypdf's sample PDFs | 2003 ms | 2016 ms | 1.0x |

`page.images` gains less because pypdf also re-encodes the image as a PNG file with Pillow. Text extraction does not gain because its time goes to parsing objects. JPEG, JPEG 2000, CCITT and JBIG2 images are decoded by other libraries and do not change.

Decoders alone, 1920x1080 image. The Ryzen column decodes a picture. The others are GitHub's CI machines on a synthetic image, one run each, so compare speedups within a column only.

| Decoder | Ryzen | Apple silicon | ARM Linux | Windows x86-64 |
|---|---:|---:|---:|---:|
| PNG Sub, RGB | 255x | 312x | 222x | 250x |
| PNG Paeth, RGB | 155x | 173x | 128x | 348x |
| PNG Average, RGB | 117x | 253x | 170x | 252x |
| LZW, text | 122x | 173x | 162x | 156x |
| PNG Up, RGB | 76x | 38x | 41x | 26x |
| RC4 | 74x | 164x | 125x | 89x |
| ASCII85 | 64x | 62x | 57x | 61x |
| PNG Paeth, grey | 50x | 61x | 44x | 132x |
| RunLength | 32x | 25x | 49x | 21x |
| TIFF predictor, RGB, zlib included | 30x | 53x | 29x | 37x |

### Against the assembly version

Version 0.1 was SSE2 assembly for x86-64 Linux only. It is in the history of the PersonalWorkspace repository at `7216d07`. Same machine and picture:

| Decoder | Assembly | Rust |
|---|---:|---:|
| PNG Sub, RGB | 0.48 ms | 0.99 ms |
| PNG Up, RGB | 0.10 ms | 0.15 ms |
| PNG Paeth, RGB | 3.3 ms | 4.0 ms |
| PNG Average, RGB | 3.2 ms | 3.3 ms |
| LZW, 1 MB of text | 0.92 ms | 1.24 ms |
| ASCII85 | 8.2 ms | 7.0 ms |
| RC4 | 6.9 ms | 6.7 ms |
| RunLength | 0.26 ms | 0.15 ms |

Whole operations differ by at most 3 ms, so the assembly was dropped.

## Same results

Bytes, exceptions and log messages match pypdf. Input the Rust code does not reproduce exactly goes to pypdf's own code. A decoder is replaced only if the source of its pypdf class matches a fingerprint in `_digests.py`, so an unknown pypdf version runs unmodified.

- `tests/test_same.py` compares both on random, damaged and truncated streams. On x86-64 Linux it passes on pypdf master at `4b6ca7c` and 16 releases from 6.13.2 to 7.4.2. On ARM Linux, macOS (Apple silicon) and Windows (x86-64) it passes on 7.4.2.
- pypdf's own offline tests, x86-64 Linux: one test fails that passes without pypdfast. `test_lzw_decoder_table_overflow` reads the codec's private `decoding_table` list, which the Rust code does not fill. The test's other checks, output and warning, hold.

## How it works

PDF files are untrusted input. All indexing is bounds-checked, and the only `unsafe` code is the arithmetic instructions in `src/simd.rs`. A bug there or elsewhere raises a Python exception and cannot write outside a buffer.

- **PNG filters** use SSE2 or NEON, which every x86-64 and ARM64 CPU has. Other CPUs use plain Rust.
- **Paeth** depends on the pixel to the left, so latency limits it. The code uses the form `t = 3c - a - b` to shorten that chain and decodes two rows at once, the second one pixel behind the first.
- **LZW** table entries are substrings of the output already written. The table holds a position and a length, and no strings are built.

One wheel per platform serves CPython 3.9 and later (abi3). Only Python 3.12 has been tested.

## Prior art

Checked December 2026 on GitHub, PyPI and the web. No native replacement for pypdf's decoders turned up. Native PDF libraries with their own APIs exist, such as pdf_oxide and pdfium. `speedshim` does a similar job for pdfplumber and pdfminer.six.

## Commands

Needs Rust 1.89 or later and a Python environment.

```sh
pip install "maturin>=1.9,<2" pytest pillow numpy
maturin develop --release
cargo test --release
python -m pytest tests                                    # about 4 minutes
python bench/kernels.py [IMAGE]
python bench/documents.py IMAGE WORKDIR PYPDF_RESOURCES   # needs pdflatex
gh workflow run pypdfast                                  # all four platforms
```
