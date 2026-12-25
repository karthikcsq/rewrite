"""Every decoder must match pypdf: same bytes, same exception, same log lines."""
import inspect
import logging
import random
import zlib
from base64 import a85encode

import pytest
from pypdf import filters
from pypdf._codecs._codecs import LzwCodec
from pypdf._crypt_providers._fallback import CryptRC4
from pypdf.generic import DictionaryObject, NameObject, NumberObject

import pypdfast

assert pypdfast.supported(), "the compiled module is missing"
random.seed(20261224)


class Records(logging.Handler):
    def __init__(self):
        super().__init__()
        self.lines = []

    def emit(self, record):
        self.lines.append((record.name, record.levelname, record.getMessage()))


def outcome(function, *args):
    handler = Records()
    logger = logging.getLogger("pypdf")
    logger.addHandler(handler)
    try:
        result = ("value", function(*args))
        assert type(result[1]) is bytes
    except Exception as error:
        result = (type(error).__name__, str(error))
    finally:
        logger.removeHandler(handler)
    return result, handler.lines


def same(function, *args):
    pypdfast.disable()
    expected = outcome(function, *args)
    status = pypdfast.enable()
    assert "rust" in status.values(), status
    try:
        actual = outcome(function, *args)
    finally:
        pypdfast.disable()
    assert actual == expected
    return expected[0]


def noise(n, kind=None):
    kind = kind or random.choice(["random", "flat", "ramp", "small"])
    if kind == "random":
        return random.randbytes(n)
    if kind == "flat":
        return bytes([random.randrange(256)]) * n
    if kind == "ramp":
        return bytes((i * 3 + random.randrange(4)) & 255 for i in range(n))
    return bytes(random.choice(b"\x00\x01\xfe\xff") for _ in range(n))


def parameters(**values):
    return DictionaryObject(
        {NameObject("/" + key): NumberObject(value) for key, value in values.items()}
    )


def test_all_decoders_replaced():
    status = pypdfast.enable()
    pypdfast.disable()
    assert {"lzw", "runlength", "rc4", "rc4_init"} <= {k for k, v in status.items() if v == "rust"}
    assert "rust" in (status.get("png"), status.get("png_flate"))
    assert not any("untested" in v for v in status.values()), status


@pytest.mark.parametrize("kind", [0, 1, 2, 3, 4, "mixed"])
@pytest.mark.parametrize("bits", [1, 2, 4, 8, 16])
def test_png(kind, bits):
    for _ in range(120):
        colors = random.choice([1, 2, 3, 4, 5, 7, 16])
        columns = random.choice([1, 2, 3, 5, 6, 8, 15, 16, 17, 21, 33, 64, 67, 130])
        n = -(-columns * colors * bits // 8)
        rows = random.randrange(1, 7)
        raw = b"".join(
            bytes([random.randrange(5) if kind == "mixed" else kind]) + noise(n) for _ in range(rows)
        )
        if random.random() < 0.1:
            raw = raw[: -random.randrange(1, n + 1)]
        same(
            filters.FlateDecode.decode,
            zlib.compress(raw),
            parameters(Predictor=15, Columns=columns, Colors=colors, BitsPerComponent=bits),
        )


def test_png_bad_filter_and_empty():
    p = parameters(Predictor=12, Columns=4)
    raw = b"\x02abcd" * 3 + b"\x07abcd" + b"\x02abcd"
    kind, message = same(filters.FlateDecode.decode, zlib.compress(raw), p)
    assert "Unsupported PNG filter 7" in message
    same(filters.FlateDecode.decode, zlib.compress(b""), p)


@pytest.mark.parametrize("bits", [1, 4, 8, 16])
def test_tiff(bits):
    for _ in range(150):
        colors, columns = random.choice([1, 2, 3, 4, 9]), random.randrange(1, 40)
        n = -(-columns * colors * bits // 8)
        data = noise(random.randrange(0, 4 * n + 1))
        same(
            filters.FlateDecode.decode,
            zlib.compress(data),
            parameters(Predictor=2, Columns=columns, Colors=colors, BitsPerComponent=bits),
        )


def lzw(data):
    return LzwCodec().encode(data)


def pack(codes):
    """Codes to bytes, with the width a decoder would use at each point."""
    bits = value = 0
    width, index, previous = 9, 258, False
    for code in codes:
        value, bits = value << width | code & (1 << width) - 1, bits + width
        if code == 256:
            width, index, previous = 9, 258, False
        else:
            if previous and index < 4096:
                index += 1
                width = 12 if index >= 2047 else 11 if index >= 1023 else 10 if index >= 511 else 9
            previous = True
    pad = -bits % 8
    return (value << pad).to_bytes((bits + pad) // 8, "big")


def test_lzw_round_trip():
    for size in [0, 1, 2, 3, 50, 700, 3000, 20000, 90000]:
        for kind in ["random", "flat", "ramp", "small"]:
            data = noise(size, kind)
            assert same(filters.LZWDecode.decode, lzw(data)) == ("value", data)


def test_lzw_damaged():
    for _ in range(3000):
        data = bytearray(lzw(noise(random.randrange(1, 1500))))
        for _ in range(random.randrange(4)):
            data[random.randrange(len(data))] = random.randrange(256)
        if random.random() < 0.5:
            data = data[: random.randrange(len(data) + 1)]
        same(filters.LZWDecode.decode, bytes(data))
        same(filters.LZWDecode.decode, random.randbytes(random.randrange(60)))


def test_lzw_code_streams():
    """Valid-looking streams with odd clears, self-references and full tables."""
    for _ in range(400):
        codes, index = [256], 258
        for _ in range(random.choice([5, 60, 900, 5500])):
            pick = random.random()
            if pick < 0.003:
                codes += [256] * random.randrange(1, 4)
                index = 258
                continue
            top = min(index, 4095)
            codes.append(random.randrange(256) if pick < 0.4 or top <= 258 else random.randrange(258, top))
            if random.random() < 0.02 and index < 4096:
                codes.append(index)
                index += 1
            index += codes[-2] != 256
        codes.append(257)
        same(filters.LZWDecode.decode, pack(codes))


def test_lzw_early_change():
    if "early_change" not in inspect.signature(LzwCodec.__init__).parameters:
        pytest.skip("this pypdf has no /EarlyChange")
    for size in (100, 3000, 30000):
        data = noise(size, "random")
        encoded = LzwCodec(early_change=0).encode(data)
        assert same(filters.LZWDecode.decode, encoded, parameters(EarlyChange=0)) == ("value", data)


def limit_of(name):
    configuration = pytest.importorskip("pypdf._configuration")
    if not hasattr(configuration.Configuration(), name):
        pytest.skip("this pypdf has no such setting")
    from pypdf import apply_configuration

    return apply_configuration


def test_limits():
    apply = limit_of("lzw_maximum_output_length")
    flat = b"a" * 5000
    runs = bytes([129, 65]) * 50 + b"\x80"
    for limit in [0, 1, 4999, 5000, 6400]:
        for name, decoder, data in (
            ("lzw", filters.LZWDecode.decode, lzw(flat)),
            ("run_length", filters.RunLengthDecode.decode, runs),
            ("ascii85", filters.ASCII85Decode.decode, a85encode(flat) + b"~>"),
        ):
            if hasattr(filters.get_configuration(), f"{name}_maximum_output_length"):
                with apply(**{f"{name}_maximum_output_length": limit}):
                    same(decoder, data)


def test_runlength():
    for _ in range(4000):
        parts = []
        for _ in range(random.randrange(8)):
            count = random.randrange(1, 129)
            if random.random() < 0.5:
                parts.append(bytes([count - 1]) + noise(count))
            elif count > 1:
                parts.append(bytes([257 - count, random.randrange(256)]))
        data = b"".join(parts) + random.choice([b"\x80", b"\x80\n", b"\x80\nxx", b"", b"\x80\x80"])
        if random.random() < 0.3:
            data = data[: random.randrange(len(data) + 1)]
        same(filters.RunLengthDecode.decode, data)
        same(filters.RunLengthDecode.decode, random.randbytes(random.randrange(40)))


def test_ascii85():
    tails = [b"~>", b"", b"~>\n", b" ~ >", b">", b"zz~>", b"!~>", b"s8W-!~>", b"s8W-\"~>", b"uuuuu~>", b"u~>"]
    for _ in range(4000):
        body = a85encode(random.choice([noise(random.randrange(70)), bytes(random.randrange(20))]))
        if random.random() < 0.3:
            body = body[: random.randrange(len(body) + 1)]
        if random.random() < 0.2 and body:
            i = random.randrange(len(body))
            body = body[:i] + random.choice([b"\n", b" ", b"z", b"y", b"v", b"\x0b", b"\x00", b"\xff"]) + body[i:]
        same(filters.ASCII85Decode.decode, random.choice([b"", b"<~"]) + body + random.choice(tails))
    big = random.randbytes(200_001)
    assert same(filters.ASCII85Decode.decode, a85encode(big, wrapcol=72) + b"~>") == ("value", big)


def test_rc4():
    def run(key, data):
        cipher = CryptRC4(key)
        first = cipher.encrypt(data)
        assert cipher.decrypt(first) == data  # the state is not consumed
        assert type(cipher.s) is bytearray
        return first + bytes(cipher.s)

    assert same(run, b"Key", b"Plaintext")[1][:9].hex() == "bbf316e8d940af0ad3"
    for _ in range(400):
        same(run, random.randbytes(random.randrange(1, 40)), random.randbytes(random.randrange(300)))
    same(run, b"", b"x")
    same(run, bytes(300), b"")
