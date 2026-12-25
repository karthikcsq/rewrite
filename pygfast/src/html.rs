//! `HtmlFormatter._format_lines` without ctags links.
use crate::stream::{Buffer, Item, Pairs, Unread, last_two, unpack};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyIterator, PyString};
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

type Opener = Arc<str>;

#[pyclass(module = "pygfast._native")]
pub struct Lines {
    /// The tokens of a lexer that nobody else reads, or any iterable of pairs.
    lexer: Option<Unread>,
    tokens: Option<Py<PyIterator>>,
    /// Returns the opening tag for a token type.
    opener: Py<PyAny>,
    separator: String,
    /// Quotes are escaped, as in Pygments up to 2.20.
    quotes: bool,
    /// Tags by token number, for tokens of `stream`.
    by_number: Vec<Option<Opener>>,
    by_token: HashMap<usize, (Py<PyAny>, Opener)>,
    /// The line so far, and the tag of its last piece.
    line: Vec<u8>,
    last: Opener,
    ready: VecDeque<Vec<u8>>,
    done: bool,
}

fn push_escaped(line: &mut Vec<u8>, text: &[u8], quotes: bool) {
    let mut rest = text;
    while let Some(i) = rest.iter().position(|c| matches!(c, b'&' | b'<' | b'>') || quotes && matches!(c, b'"' | b'\''))
    {
        line.extend_from_slice(&rest[..i]);
        line.extend_from_slice(match rest[i] {
            b'&' => b"&amp;",
            b'<' => b"&lt;",
            b'>' => b"&gt;",
            b'"' => b"&quot;",
            _ => b"&#39;",
        });
        rest = &rest[i + 1..];
    }
    line.extend_from_slice(rest);
}

const CLOSE: &[u8] = b"</span>";

/// UTF-8, in which lone surrogates are encoded too.
fn utf8<'a>(value: &'a Bound<'_, PyAny>) -> PyResult<Cow<'a, [u8]>> {
    let value = value.cast::<PyString>()?;
    if let Ok(text) = value.to_str() {
        return Ok(text.as_bytes().into());
    }
    Ok(value.call_method1("encode", ("utf-8", "surrogatepass"))?.extract::<Vec<u8>>()?.into())
}

impl Lines {
    fn opener(&mut self, token: &Bound<'_, PyAny>) -> PyResult<Opener> {
        let key = token.as_ptr() as usize;
        if let Some((_, tag)) = self.by_token.get(&key) {
            return Ok(tag.clone());
        }
        let tag: Opener = self.opener.bind(token.py()).call1((token,))?.extract::<String>()?.into();
        self.by_token.insert(key, (token.clone().unbind(), tag.clone()));
        Ok(tag)
    }

    fn add(&mut self, tag: Opener, value: &[u8]) {
        let mut parts = value.split(|&c| c == b'\n');
        let last = parts.next_back().unwrap_or(b"");
        for part in parts {
            if self.line.is_empty() {
                if !part.is_empty() {
                    self.line.extend_from_slice(tag.as_bytes());
                    push_escaped(&mut self.line, part, self.quotes);
                    if !tag.is_empty() {
                        self.line.extend_from_slice(CLOSE);
                    }
                }
            } else {
                if !part.is_empty() && self.last != tag {
                    if !self.last.is_empty() {
                        self.line.extend_from_slice(CLOSE);
                    }
                    self.line.extend_from_slice(tag.as_bytes());
                    self.last = tag.clone();
                }
                push_escaped(&mut self.line, part, self.quotes);
                if !self.last.is_empty() {
                    self.line.extend_from_slice(CLOSE);
                }
            }
            self.line.extend_from_slice(self.separator.as_bytes());
            let size = self.line.len();
            self.ready.push_back(std::mem::replace(&mut self.line, Vec::with_capacity(size)));
        }
        if last.is_empty() {
            return;
        }
        if self.line.is_empty() || self.last != tag {
            if !self.line.is_empty() && !self.last.is_empty() {
                self.line.extend_from_slice(CLOSE);
            }
            self.line.extend_from_slice(tag.as_bytes());
            self.last = tag;
        }
        push_escaped(&mut self.line, last, self.quotes);
    }

    fn add_part(&mut self, tag: Opener, text: &Buffer, from: usize, to: usize) {
        match text {
            Buffer::Ascii(text) => self.add(tag, &text[from..to]),
            Buffer::Wide(text) => {
                let value: String = text[from..to].iter().filter_map(|&c| char::from_u32(c)).collect();
                self.add(tag, value.as_bytes());
            }
        }
    }

    fn read(&mut self, py: Python<'_>, source: &mut Unread) -> PyResult<bool> {
        while self.ready.is_empty() {
            let foreign = match source {
                Unread::Stream(stream) => match stream.step(py)? {
                    Item::End => return Ok(false),
                    Item::Token(token, from, to) => {
                        let tag = match self.by_number.get(token as usize) {
                            Some(Some(tag)) => tag.clone(),
                            _ => {
                                let tag = self.opener(stream.table.get().tokens[token as usize].bind(py))?;
                                self.by_number.resize(self.by_number.len().max(token as usize + 1), None);
                                self.by_number[token as usize] = Some(tag.clone());
                                tag
                            }
                        };
                        self.add_part(tag, &stream.buffer, from, to);
                        continue;
                    }
                    Item::Typed(token, from, to) => {
                        let tag = self.opener(token.bind(py))?;
                        self.add_part(tag, &stream.buffer, from, to);
                        continue;
                    }
                    Item::Foreign(item) => item.into_bound(py),
                },
                Unread::Items(items) => match items.bind(py).clone().next() {
                    None => return Ok(false),
                    Some(item) => item?,
                },
                Unread::Lexer(..) => unreachable!(),
            };
            let (token, value) = last_two(&foreign)?;
            let tag = self.opener(&token)?;
            self.add(tag, &utf8(&value)?);
        }
        Ok(true)
    }

    /// Handles tokens until a line is complete. False at the end.
    fn fill(&mut self, py: Python<'_>) -> PyResult<bool> {
        if let Some(mut source) = self.lexer.take() {
            source.open(py)?;
            let more = self.read(py, &mut source)?;
            self.lexer = more.then_some(source);
            return Ok(more);
        }
        if let Some(tokens) = &self.tokens {
            let mut tokens = tokens.bind(py).clone();
            while self.ready.is_empty() {
                let Some(item) = tokens.next() else { return Ok(false) };
                let [token, value] = unpack(&item?)?;
                let tag = self.opener(&token)?;
                self.add(tag, &utf8(&value)?);
            }
        }
        Ok(true)
    }
}

#[pymethods]
impl Lines {
    #[new]
    fn new(source: Bound<'_, PyAny>, opener: Py<PyAny>, separator: String, quotes: bool) -> PyResult<Self> {
        let unread = |pairs: &Bound<'_, Pairs>| pairs.borrow_mut().source.take();
        let lexer = source.cast::<Pairs>().ok().and_then(unread);
        Ok(Self {
            tokens: if lexer.is_some() { None } else { Some(source.try_iter()?.unbind()) },
            lexer,
            opener,
            separator,
            quotes,
            by_number: vec![],
            by_token: HashMap::new(),
            line: vec![],
            last: "".into(),
            ready: VecDeque::new(),
            done: false,
        })
    }

    fn __iter__(this: PyRef<'_, Self>) -> PyRef<'_, Self> {
        this
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<(u8, Bound<'py, PyAny>)>> {
        if self.ready.is_empty() && !self.done && !self.fill(py).inspect_err(|_| self.done = true)? {
            self.done = true;
            if !self.line.is_empty() {
                if !self.last.is_empty() {
                    self.line.extend_from_slice(CLOSE);
                }
                self.line.extend_from_slice(self.separator.as_bytes());
                self.ready.push_back(std::mem::take(&mut self.line));
            }
        }
        let Some(line) = self.ready.pop_front() else { return Ok(None) };
        let text = match std::str::from_utf8(&line) {
            Ok(text) => PyString::new(py, text).into_any(),
            Err(_) => PyBytes::new(py, &line).call_method1("decode", ("utf-8", "surrogatepass"))?,
        };
        Ok(Some((1, text)))
    }
}
