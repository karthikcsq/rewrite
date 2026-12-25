"""Rust stream decoders for pypdf.

    import pypdfast
    pypdfast.enable()

pypdf is then used as before. Results, exceptions and log messages are the
same; whatever the Rust code does not reproduce exactly runs pypdf's own code.
"""

import hashlib
import importlib
import inspect
import math

from ._digests import DIGESTS

try:
    from . import _native
except ImportError:  # not built for this platform
    _native = None

__version__ = "0.2.0"
__all__ = ["disable", "enable", "status", "supported"]

_originals = {}  # target name -> (owner, attribute, original descriptor)
_status = {}


def supported():
    """Whether the compiled decoders load here."""
    return _native is not None


# Each factory gets the original callable and returns its replacement.

def _png(original):
    module = importlib.import_module(original.__module__)
    # pypdf up to 7.4 passes the number of columns and derives the pixel size.
    by_columns = "columns" in inspect.signature(original).parameters

    def _decode_png_prediction(data, bpp, row_length):
        n = row_length - 1
        size = bpp
        if by_columns and n >= 1:
            size = n // bpp
            if size == 0 and not set(data[::row_length]) - {0, 2}:
                size = 1  # pixels below one byte: these filters do not look left
        if type(data) is not bytes or not 1 <= size <= n:
            return original(data, bpp, row_length)
        if not data:
            return b""
        remainder = len(data) % row_length
        if remainder:
            module.logger_warning(
                "Image data is not rectangular. Adding padding.", source=module.__name__
            )
            data += b"\x00" * (row_length - remainder)
        output, done = _native.png_unfilter(data, n, size)
        if done != len(data) // row_length:  # pypdf raises on the first row of this slice
            return original(data[done * row_length : (done + 1) * row_length], bpp, row_length)
        return output

    return staticmethod(_decode_png_prediction)


def _tiff(original):
    from pypdf._codecs import _predictors

    def decode(self, data):
        if self._parameters.get("/Predictor", 1) == 2 and type(data) is bytes and data:
            columns, colors, bits = self._get_parameters(self._parameters)
            n = math.ceil(columns * colors * bits / 8)
            bpp = n // columns
            limit = _predictors.get_configuration().flate_maximum_row_length
            if bits != 16 and bpp >= 1 and n + 1 <= limit:
                return _native.tiff_unpredict(data, n, bpp)
        return original(self, data)

    return decode


def _lzw(original):
    from pypdf._codecs import _codecs

    def decode(self, data):
        limit = self.max_output_length
        early = getattr(self, "early_change", 1)
        if type(data) is not bytes or early not in (0, 1) or not 0 <= limit < 2**40:
            return original(self, data)
        result = _native.lzw_decode(data, early, limit)
        if result is None:
            return original(self, data)
        output, length, ignored = result
        for _ in range(ignored):
            _codecs.logger_warning("Ignoring too large LZW table index.", source=_codecs.__name__)
        if output is None:
            raise _codecs.LimitReachedError(
                f"Limit reached while decompressing: {length} > {limit}"
            )
        return output

    return decode


def _run_length(original):
    from pypdf import filters

    def decode(data, decode_parms=None, **kwargs):
        limit = filters.get_configuration().run_length_maximum_output_length
        if type(data) is not bytes or not 0 <= limit < 2**62:
            return original(data, decode_parms, **kwargs)
        output, consumed, code = _native.run_length_decode(data, limit)
        message = None
        if code == 3:
            raise filters.LimitReachedError("Limit reached while decompressing.")
        if code == 1:
            message = "missing EOD in RunLengthDecode, check if output is OK"
        elif code == 2:
            message = "Missing EOD in RunLengthDecode, check if output is OK"
        elif consumed < len(data):
            if consumed == len(data) - 1 and data.endswith(b"\n"):
                message = "Found trailing newline in stream data, check if output is OK"
            else:
                message = "Early EOD in RunLengthDecode, check if output is OK"
        if message:
            filters.logger_warning(message, source=filters.__name__)
        return output

    return staticmethod(decode)


def _ascii85(original):
    from pypdf import filters

    def _decode_chunked(data, *, adobe, limit):
        body = data
        if type(data) is not bytes or (adobe and not data.endswith(b"~>")):
            return original(data, adobe=adobe, limit=limit)
        if adobe:
            body = data[2:-2] if data.startswith(b"<~") else data[:-2]
        body = body.translate(None, filters.WHITESPACES_AS_BYTES)
        if not body:
            return b""
        output = _native.ascii85_decode(body)
        if output is None or len(output) > limit:  # let pypdf build the exception
            return original(data, adobe=adobe, limit=limit)
        return output

    return staticmethod(_decode_chunked)


def _rc4_init(original):
    def __init__(self, key):  # noqa: N807
        if type(key) is not bytes or not key:
            original(self, key)
            return
        self.s = bytearray(_native.rc4_state(key))

    return __init__


def _rc4_encrypt(original):
    def encrypt(self, data):
        if type(data) is not bytes or not data or len(self.s) != 256:
            return original(self, data)
        return _native.rc4_xor(bytes(self.s), data)

    return encrypt


_TARGETS = {
    "png": ("pypdf._codecs._predictors", "Predictor", "_decode_png_prediction", _png),
    "png_flate": ("pypdf.filters", "FlateDecode", "_decode_png_prediction", _png),
    "tiff": ("pypdf._codecs._predictors", "Predictor", "decode", _tiff),
    "lzw": ("pypdf._codecs._codecs", "LzwCodec", "decode", _lzw),
    "runlength": ("pypdf.filters", "RunLengthDecode", "decode", _run_length),
    "ascii85": ("pypdf.filters", "ASCII85Decode", "_decode_chunked", _ascii85),
    "rc4_init": ("pypdf._crypt_providers._fallback", "CryptRC4", "__init__", _rc4_init),
    "rc4": ("pypdf._crypt_providers._fallback", "CryptRC4", "encrypt", _rc4_encrypt),
}


def _digest(cls):
    """Identify a class by its source, helpers included."""
    return hashlib.sha256(inspect.getsource(cls).encode()).hexdigest()[:16]


def enable():
    """Replace pypdf's decoders. Returns the status of each one."""
    if not supported():
        _status.update(dict.fromkeys(_TARGETS, "pypdf: not built for this platform"))
        return status()
    for name, (module, class_name, attribute, factory) in _TARGETS.items():
        if name in _originals:
            continue
        try:
            owner = getattr(importlib.import_module(module), class_name)
            descriptor = owner.__dict__[attribute]
        except (ImportError, AttributeError, KeyError):
            _status[name] = "not in this pypdf version"
            continue
        try:
            known = _digest(owner) in DIGESTS[class_name]
        except (OSError, TypeError):  # no source to compare with
            known = False
        if not known:
            _status[name] = "pypdf: untested version"
            continue
        replacement = factory(getattr(owner, attribute))
        _originals[name] = (owner, attribute, descriptor)
        setattr(owner, attribute, replacement)
        _status[name] = "rust"
    return status()


def disable():
    """Put pypdf's own decoders back."""
    for name, (owner, attribute, descriptor) in _originals.items():
        setattr(owner, attribute, descriptor)
        _status[name] = "pypdf: disabled"
    _originals.clear()


def status():
    """Which implementation each decoder uses."""
    return dict(_status)
