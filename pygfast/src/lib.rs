//! Pygments' lexer loop and HTML lines, with a regex engine that follows
//! Python's `re`. `python/pygfast/__init__.py` puts them in place.
#![deny(unsafe_op_in_unsafe_fn)]
#![allow(clippy::too_many_arguments, clippy::type_complexity)]

mod found;
mod html;
mod json;
mod parse;
mod program;
mod stream;
mod table;
mod unicode;

use pyo3::prelude::*;
use pyo3::types::PyString;

/// Spans of the match and its groups, for tests. `None`: not matched.
/// Raises ValueError for a pattern that is left to `re`.
#[pyfunction]
fn spans(
    py: Python<'_>,
    pattern: Bound<'_, PyString>,
    flags: u32,
    text: Bound<'_, PyString>,
    pos: usize,
) -> PyResult<Option<Vec<Option<(usize, usize)>>>> {
    let program = table::Matcher::new(pattern.unbind(), flags | parse::UNICODE).program(py, true)?;
    let program = program.ok_or_else(|| pyo3::exceptions::PyValueError::new_err("not supported"))?;
    let mut scratch = program::Scratch::default();
    let found = match stream::Buffer::new(py, &text)?.unwrap() {
        stream::Buffer::Ascii(text) => program.run(py, &text[..], pos, text.len(), &mut scratch)?,
        stream::Buffer::Wide(text) => program.run(py, &text[..], pos, text.len(), &mut scratch)?,
    };
    Ok(found.map(|end| {
        let groups = (1..=program.groups).map(|group| scratch.group(group));
        std::iter::once(Some((pos, end))).chain(groups).collect()
    }))
}

#[pyfunction]
fn setup(page: Py<PyAny>, fixes: Vec<(u32, Vec<u32>)>, empty_non_boundary: bool) {
    unicode::setup(page, fixes, empty_non_boundary);
}

#[pymodule(gil_used = false)]
fn _native(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_function(wrap_pyfunction!(setup, m)?)?;
    m.add_function(wrap_pyfunction!(spans, m)?)?;
    m.add_function(wrap_pyfunction!(table::matcher, m)?)?;
    m.add_function(wrap_pyfunction!(table::table, m)?)?;
    m.add_function(wrap_pyfunction!(stream::stream, m)?)?;
    m.add_function(wrap_pyfunction!(stream::json_stream, m)?)?;
    m.add_function(wrap_pyfunction!(table::token_table, m)?)?;
    m.add_class::<table::Pygments>()?;
    m.add_class::<html::Lines>()?;
    m.add_class::<stream::Pairs>()?;
    Ok(())
}
