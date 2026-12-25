//! The Python side of the decoders. `python/pypdfast/__init__.py` calls these
//! and keeps everything that is about pypdf itself: warnings, exceptions,
//! settings and versions.
#![deny(unsafe_code)]

mod codecs;
mod predictor;
mod simd;

use codecs::{Lzw, RunEnd};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyBytes;

fn check(valid: bool, message: &'static str) -> PyResult<()> {
    if valid { Ok(()) } else { Err(PyValueError::new_err(message)) }
}

/// Returns (output, rows done).
#[pyfunction]
fn png_unfilter<'py>(py: Python<'py>, data: &[u8], n: usize, bpp: usize) -> PyResult<(Bound<'py, PyBytes>, usize)> {
    check(n > 0 && bpp > 0 && data.len().is_multiple_of(n + 1), "bad row or pixel size")?;
    let mut done = 0;
    let output = PyBytes::new_with(py, data.len() / (n + 1) * n, |out| {
        done = py.detach(|| predictor::png_unfilter(data, out, n, bpp));
        Ok(())
    })?;
    Ok((output, done))
}

#[pyfunction]
fn tiff_unpredict<'py>(py: Python<'py>, data: &[u8], n: usize, bpp: usize) -> PyResult<Bound<'py, PyBytes>> {
    check(n > 0 && bpp > 0, "bad row or pixel size")?;
    PyBytes::new_with(py, data.len(), |out| {
        py.detach(|| predictor::tiff_unpredict(data, out, n, bpp));
        Ok(())
    })
}

/// Returns (output, output length, codes ignored because the table was full).
/// The output is None if it is over the limit. Returns None for invalid data.
#[pyfunction]
#[allow(clippy::type_complexity)]
fn lzw_decode<'py>(
    py: Python<'py>,
    data: &[u8],
    early: usize,
    limit: usize,
) -> PyResult<Option<(Option<Bound<'py, PyBytes>>, usize, u64)>> {
    check(early <= 1 && limit < 1 << 40, "bad early change or limit")?;
    Ok(match py.detach(|| codecs::lzw(data, early, limit)) {
        Lzw::Done { output, ignored } => Some((Some(PyBytes::new(py, &output)), output.len(), ignored)),
        Lzw::OverLimit { length, ignored } => Some((None, length, ignored)),
        Lzw::Unsupported => None,
    })
}

/// Returns (output, input bytes used, how it ended), see `RunEnd`.
#[pyfunction]
fn run_length_decode<'py>(py: Python<'py>, data: &[u8], limit: usize) -> (Bound<'py, PyBytes>, usize, u8) {
    let (output, used, end) = py.detach(|| codecs::run_length(data, limit));
    let output = if end == RunEnd::OverLimit { &[] } else { &output[..] };
    (PyBytes::new(py, output), used, end as u8)
}

/// Returns None for invalid data.
#[pyfunction]
fn ascii85_decode<'py>(py: Python<'py>, data: &[u8]) -> Option<Bound<'py, PyBytes>> {
    py.detach(|| codecs::ascii85(data)).map(|output| PyBytes::new(py, &output))
}

#[pyfunction]
fn rc4_state<'py>(py: Python<'py>, key: &[u8]) -> PyResult<Bound<'py, PyBytes>> {
    check(!key.is_empty(), "empty key")?;
    Ok(PyBytes::new(py, &codecs::rc4_state(key)))
}

#[pyfunction]
fn rc4_xor<'py>(py: Python<'py>, state: &[u8], data: &[u8]) -> PyResult<Bound<'py, PyBytes>> {
    let state = state.try_into().map_err(|_| PyValueError::new_err("the state must be 256 bytes"))?;
    PyBytes::new_with(py, data.len(), |out| {
        py.detach(|| codecs::rc4_xor(state, data, out));
        Ok(())
    })
}

#[pymodule(gil_used = false)]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(png_unfilter, m)?)?;
    m.add_function(wrap_pyfunction!(tiff_unpredict, m)?)?;
    m.add_function(wrap_pyfunction!(lzw_decode, m)?)?;
    m.add_function(wrap_pyfunction!(run_length_decode, m)?)?;
    m.add_function(wrap_pyfunction!(ascii85_decode, m)?)?;
    m.add_function(wrap_pyfunction!(rc4_state, m)?)?;
    m.add_function(wrap_pyfunction!(rc4_xor, m)?)?;
    Ok(())
}
