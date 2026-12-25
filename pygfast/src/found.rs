//! The match object given to Python callbacks.
use crate::stream::substring;
use crate::table::Matcher;
use pyo3::exceptions::PyIndexError;
use pyo3::prelude::*;
use pyo3::types::{PyString, PyTuple};

/// Behaves as `re.Match`. Whatever is rarely used comes from a real one.
#[pyclass(frozen, module = "pygfast._native")]
pub struct Match {
    pub text: Py<PyString>,
    pub matcher: Py<Matcher>,
    pub pos: usize,
    /// The `endpos` argument, if there was one.
    pub limit: Option<usize>,
    /// Of the match and its groups.
    pub spans: Vec<Option<(usize, usize)>>,
}

impl Match {
    fn real<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let method = self.matcher.get().method(py)?;
        match self.limit {
            Some(limit) => method.call1((&self.text, self.pos, limit)),
            None => method.call1((&self.text, self.pos)),
        }
    }

    fn number(&self, group: Option<&Bound<'_, PyAny>>, py: Python<'_>) -> PyResult<usize> {
        let Some(group) = group else { return Ok(0) };
        let number = if group.is_instance_of::<PyString>() {
            self.real(py)?
                .getattr("re")?
                .getattr("groupindex")?
                .get_item(group)
                .ok()
                .map(|n| n.extract())
                .transpose()?
        } else {
            group.extract::<usize>().ok()
        };
        number.filter(|&n| n < self.spans.len()).ok_or_else(|| PyIndexError::new_err("no such group"))
    }

    fn value<'py>(&self, py: Python<'py>, number: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        self.spans[number].map(|(from, to)| substring(self.text.bind(py), from, to)).transpose()
    }
}

#[pymethods]
impl Match {
    #[pyo3(signature = (*groups))]
    fn group<'py>(&self, py: Python<'py>, groups: &Bound<'py, PyTuple>) -> PyResult<Bound<'py, PyAny>> {
        if groups.len() < 2 {
            let group = groups.iter().next();
            return Ok(self.value(py, self.number(group.as_ref(), py)?)?.into_pyobject(py)?);
        }
        let values: PyResult<Vec<_>> =
            groups.iter().map(|group| self.value(py, self.number(Some(&group), py)?)).collect();
        Ok(PyTuple::new(py, values?)?.into_any())
    }

    fn __getitem__<'py>(&self, py: Python<'py>, group: Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyAny>>> {
        self.value(py, self.number(Some(&group), py)?)
    }

    #[pyo3(signature = (default=None))]
    fn groups<'py>(&self, py: Python<'py>, default: Option<Bound<'py, PyAny>>) -> PyResult<Bound<'py, PyTuple>> {
        let values: PyResult<Vec<_>> =
            (1..self.spans.len()).map(|number| Ok(self.value(py, number)?.or_else(|| default.clone()))).collect();
        PyTuple::new(py, values?)
    }

    #[pyo3(signature = (group=None))]
    fn start(&self, py: Python<'_>, group: Option<Bound<'_, PyAny>>) -> PyResult<isize> {
        Ok(self.spans[self.number(group.as_ref(), py)?].map_or(-1, |(from, _)| from as isize))
    }

    #[pyo3(signature = (group=None))]
    fn end(&self, py: Python<'_>, group: Option<Bound<'_, PyAny>>) -> PyResult<isize> {
        Ok(self.spans[self.number(group.as_ref(), py)?].map_or(-1, |(_, to)| to as isize))
    }

    #[pyo3(signature = (group=None))]
    fn span(&self, py: Python<'_>, group: Option<Bound<'_, PyAny>>) -> PyResult<(isize, isize)> {
        Ok(self.spans[self.number(group.as_ref(), py)?].map_or((-1, -1), |(from, to)| (from as isize, to as isize)))
    }

    fn __getattr__<'py>(&self, py: Python<'py>, name: Bound<'py, PyString>) -> PyResult<Bound<'py, PyAny>> {
        self.real(py)?.getattr(name)
    }

    fn __repr__(&self, py: Python<'_>) -> PyResult<String> {
        Ok(self.real(py)?.repr()?.to_string())
    }
}
