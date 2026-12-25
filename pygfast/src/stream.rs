//! The loops of `RegexLexer` and `ExtendedRegexLexer`.
use crate::found::Match;
use crate::program::{Scratch, Text, class_at};
use crate::table::{Action, ERROR, EXTENDED_NEWLINE, GroupAction, Move, NEWLINE, Rule, Table, Using};
use crate::{json, unicode};
use pyo3::exceptions::{PyIndexError, PyKeyError, PyRecursionError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyIterator, PyList, PyMapping, PyString, PyTuple};

/// How many lexers may be nested. Python's own limit allows Pygments fewer.
const MAX_DEPTH: u32 = 500;

pub enum Buffer {
    Ascii(Vec<u8>),
    Wide(Vec<u32>),
}

impl Buffer {
    /// `None` if the text has lone surrogates or is too long.
    pub fn new(py: Python<'_>, text: &Bound<'_, PyString>) -> PyResult<Option<Self>> {
        let Ok(text) = text.to_str() else { return Ok(None) };
        if text.len() >= u32::MAX as usize / 2 {
            return Ok(None);
        }
        if text.is_ascii() {
            return Ok(Some(Self::Ascii(text.as_bytes().to_vec())));
        }
        let mut page = u32::MAX;
        let mut wide = Vec::with_capacity(text.len());
        for c in text.chars().map(u32::from) {
            if c >= 128 && c >> 8 != page {
                page = c >> 8;
                unicode::load(py, c)?;
                // The lowercase of a character may be on another page.
                for low in page << 8..(page + 1) << 8 {
                    unicode::load(py, unicode::lower(low))?;
                }
            }
            wide.push(c);
        }
        Ok(Some(Self::Wide(wide)))
    }

    fn slice(&self, from: usize, to: usize) -> Self {
        match self {
            Self::Ascii(text) => Self::Ascii(text[from..to].to_vec()),
            Self::Wide(text) => Self::Wide(text[from..to].to_vec()),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Ascii(text) => text.len(),
            Self::Wide(text) => text.len(),
        }
    }

    fn at(&self, i: usize) -> u32 {
        match self {
            Self::Ascii(text) => text.at(i),
            Self::Wide(text) => text.at(i),
        }
    }
}

/// One step of a stream.
pub enum Item {
    /// (token, start, end), positions in this stream's text
    Token(u32, usize, usize),
    /// The same with a token type of another lexer.
    Typed(Py<PyAny>, usize, usize),
    /// What a Python callback yielded.
    Foreign(Py<PyAny>),
    End,
}

/// The rule being carried out.
struct Current {
    state: u32,
    rule: u16,
    /// The next group to handle. 0 if a Python function does the whole match.
    group: usize,
    end: usize,
}

/// Where the current rule's items come from.
enum Source {
    /// A Python callback.
    Callback(Py<PyIterator>),
    /// Another lexer on a part of the text that starts at the number.
    Lexer(Box<Stream>, usize),
    /// The same, if it is not one of ours.
    Foreign(Py<PyIterator>, usize),
}

/// Gives tokens of one type another one if their text is in a set.
struct Recolor {
    from: Py<PyAny>,
    words: Py<PyAny>,
    to: Py<PyAny>,
}

#[pyclass(module = "pygfast._native")]
pub struct Stream {
    pub table: Py<Table>,
    lexer: Py<PyAny>,
    pub text: Py<PyString>,
    pub buffer: Buffer,
    pos: usize,
    end: usize,
    stack: Vec<u32>,
    /// A `LexerContext`, for ExtendedRegexLexer.
    context: Option<Py<PyAny>>,
    current: Option<Current>,
    source: Option<Source>,
    /// Items found in advance, and how many were taken.
    prepared: Option<(Vec<(u32, u32, u32)>, usize)>,
    /// The lexer's class has the usual get_tokens_unprocessed().
    plain: bool,
    scratch: Scratch,
    recolor: Option<Recolor>,
    /// How many streams this one is inside of.
    depth: u32,
    done: bool,
}

fn find<T: Text>(
    py: Python<'_>,
    text: T,
    stream: &mut Scratch,
    rules: &[Rule],
    ready: &crate::table::Ready,
    pos: usize,
    end: usize,
    python: &dyn Fn(&Rule) -> PyResult<Option<usize>>,
) -> PyResult<Option<(u16, usize)>> {
    for &index in ready.rules_for(class_at(text, pos, end)) {
        let found = match &ready.programs[index as usize] {
            Some(program) => program.run(py, text, pos, end, stream)?,
            None => python(&rules[index as usize])?,
        };
        if let Some(end) = found {
            return Ok(Some((index, end)));
        }
    }
    Ok(None)
}

impl Stream {
    fn substring<'py>(&self, py: Python<'py>, from: usize, to: usize) -> PyResult<Bound<'py, PyAny>> {
        substring(self.text.bind(py), from, to)
    }

    fn state_id(&self, name: &Bound<'_, PyAny>) -> PyResult<u32> {
        let known = name.extract::<&str>().ok().and_then(|name| self.table.get().names.get(name));
        known.copied().ok_or_else(|| PyKeyError::new_err(name.clone().unbind()))
    }

    /// Give a callback the current position and stack.
    fn write_context(&self, py: Python<'_>) -> PyResult<()> {
        let Some(context) = &self.context else { return Ok(()) };
        let context = context.bind(py);
        context.setattr("pos", self.pos)?;
        let names = self.stack.iter().map(|&id| self.table.get().states[id as usize].name.as_str());
        let names = PyList::new(py, names)?;
        let stack = context.getattr("stack")?;
        stack.cast::<PyList>()?.set_slice(0, usize::MAX >> 1, &names)?;
        Ok(())
    }

    fn read_context(&mut self, py: Python<'_>) -> PyResult<()> {
        let Some(context) = &self.context else { return Ok(()) };
        let context = context.bind(py).clone();
        self.pos = context.getattr("pos")?.extract()?;
        self.end = context.getattr("end")?.extract::<usize>()?.min(self.buffer.len());
        self.stack.clear();
        for name in context.getattr("stack")?.cast_into::<PyList>()? {
            let id = self.state_id(&name)?;
            self.stack.push(id);
        }
        Ok(())
    }

    fn apply(&mut self, moves: &[Move]) -> PyResult<()> {
        for &step in moves {
            match step {
                Move::Push(state) => self.stack.push(state),
                Move::Pop(count) => self.stack.truncate(self.stack.len().saturating_sub(count).max(1)),
                Move::Again => {
                    let top = *self.stack.last().ok_or_else(|| PyIndexError::new_err("list index out of range"))?;
                    self.stack.push(top);
                }
            }
        }
        Ok(())
    }

    /// Like `next()`, without building Python objects.
    pub fn step(&mut self, py: Python<'_>) -> PyResult<Item> {
        if self.done {
            return Ok(Item::End);
        }
        let item = self.advance(py);
        if matches!(item, Ok(Item::End) | Err(_)) {
            self.done = true;
            if matches!(item, Ok(Item::End)) {
                self.write_context(py)?;
            }
        }
        let Some(recolor) = &self.recolor else { return item };
        let (from, to) = match &item {
            Ok(Item::Token(token, from, to)) if self.table.get().tokens[*token as usize].is(&recolor.from) => {
                (*from, *to)
            }
            Ok(Item::Typed(token, from, to)) if token.is(&recolor.from) => (*from, *to),
            Ok(Item::Foreign(item)) => {
                let [index, kind, value] = unpack(item.bind(py))?;
                if kind.is(&recolor.from) && recolor.words.bind(py).contains(&value)? {
                    return Ok(Item::Foreign((index, &recolor.to, value).into_pyobject(py)?.into_any().unbind()));
                }
                return Ok(Item::Foreign(item.clone_ref(py)));
            }
            _ => return item,
        };
        if recolor.words.bind(py).contains(self.substring(py, from, to)?)? {
            return Ok(Item::Typed(recolor.to.clone_ref(py), from, to));
        }
        item
    }

    fn advance(&mut self, py: Python<'_>) -> PyResult<Item> {
        let table = self.table.clone_ref(py);
        let table = table.get();
        loop {
            let direct = self.current.as_ref().is_some_and(|current| current.group == 0);
            match &mut self.source {
                None => {}
                Some(Source::Callback(callback)) => {
                    if let Some(item) = callback.bind(py).clone().next() {
                        let item = item?;
                        // bygroups() drops empty items
                        if direct || item.is_truthy()? {
                            return Ok(Item::Foreign(item.unbind()));
                        }
                        continue;
                    }
                    self.source = None;
                    if direct {
                        self.read_context(py)?;
                    }
                }
                Some(Source::Lexer(stream, offset)) => {
                    let (offset, same) = (*offset, stream.table.is(&self.table));
                    match stream.step(py)? {
                        Item::Token(token, from, to) if same => {
                            return Ok(Item::Token(token, from + offset, to + offset));
                        }
                        Item::Token(token, from, to) => {
                            let token = stream.table.get().tokens[token as usize].clone_ref(py);
                            return Ok(Item::Typed(token, from + offset, to + offset));
                        }
                        Item::Typed(token, from, to) => return Ok(Item::Typed(token, from + offset, to + offset)),
                        Item::Foreign(item) => return Ok(Item::Foreign(shift(item.bind(py), offset)?)),
                        Item::End => self.source = None,
                    }
                }
                Some(Source::Foreign(items, offset)) => {
                    let offset = *offset;
                    if let Some(item) = items.bind(py).clone().next() {
                        return Ok(Item::Foreign(shift(&item?, offset)?));
                    }
                    self.source = None;
                }
            }
            if let Some((items, taken)) = &mut self.prepared {
                let Some(&(token, from, to)) = items.get(*taken) else { return Ok(Item::End) };
                *taken += 1;
                return Ok(Item::Token(token, from as usize, to as usize));
            }
            if let Some(Current { state, rule, mut group, end }) = self.current {
                let rule = &table.states[state as usize].rules()?[rule as usize];
                if let Action::Groups(actions) = &rule.action
                    && group > 0
                {
                    while let Some(action) = actions.get(group - 1) {
                        let number = group;
                        group += 1;
                        self.current.as_mut().unwrap().group = group;
                        let Some((from, to)) = self.scratch.group(number) else { continue };
                        match action {
                            GroupAction::Token(token) if to > from => {
                                return Ok(Item::Token(*token, from, to));
                            }
                            GroupAction::Call(call) => {
                                let value = substring(self.text.bind(py), from, to)?;
                                let part = table.pygments.get().pseudo_match.bind(py).call1((from, value))?;
                                let items = call.bind(py).call1((&self.lexer, part, py.None()))?;
                                self.source = Some(Source::Callback(items.try_iter()?.unbind()));
                                break;
                            }
                            GroupAction::Using(using) => {
                                self.use_lexer(py, using, from, to)?;
                                break;
                            }
                            _ => {}
                        }
                    }
                    if self.source.is_some() {
                        continue;
                    }
                }
                // Callbacks of an ExtendedRegexLexer set the position.
                self.current = None;
                if self.context.is_none()
                    || matches!(rule.action, Action::Token(_) | Action::Groups(_) | Action::Using(_))
                {
                    self.pos = end;
                }
                self.apply(&rule.moves)?;
            }

            let id = *self.stack.last().ok_or_else(|| PyIndexError::new_err("list index out of range"))?;
            let state = &table.states[id as usize];
            let ready = state.ready(py)?;
            let rules = state.rules()?;
            let (pos, end) = (self.pos, self.end);
            let extended = self.context.is_some();
            let python_match = |rule: &Rule| {
                let method = rule.method.bind(py);
                if extended { method.call1((&self.text, pos, end)) } else { method.call1((&self.text, pos)) }
            };
            let python_end = |rule: &Rule| {
                let found = python_match(rule)?;
                if found.is_none() { Ok(None) } else { found.call_method0("end")?.extract().map(Some) }
            };
            let found = if pos > end {
                None
            } else {
                match &self.buffer {
                    Buffer::Ascii(text) => {
                        find(py, &text[..end], &mut self.scratch, rules, ready, pos, end, &python_end)?
                    }
                    Buffer::Wide(text) => {
                        find(py, &text[..end], &mut self.scratch, rules, ready, pos, end, &python_end)?
                    }
                }
            };
            let Some((index, stop)) = found else {
                if pos >= end {
                    return Ok(Item::End);
                }
                self.pos += 1;
                if self.buffer.at(pos) != 10 {
                    return Ok(Item::Token(ERROR, pos, pos + 1));
                }
                self.stack.clear();
                self.stack.push(table.names["root"]);
                if !extended {
                    return Ok(Item::Token(NEWLINE, pos, pos + 1));
                }
                return Ok(Item::Token(EXTENDED_NEWLINE, pos, pos + 1));
            };
            let rule = &rules[index as usize];
            self.current = Some(Current { state: id, rule: index, group: 0, end: stop });
            let by_python = ready.programs[index as usize].is_none();
            match &rule.action {
                Action::None => {}
                Action::Token(token) => return Ok(Item::Token(*token, pos, stop)),
                Action::Groups(actions)
                    if !by_python
                        && !(extended && actions.iter().any(|action| matches!(action, GroupAction::Call(_)))) =>
                {
                    self.current.as_mut().unwrap().group = 1;
                }
                // Too much for here: the function from the table does it all.
                Action::Groups(_) => {
                    let call = rule.original.clone_ref(py);
                    self.start(py, call, python_match(rule)?.unbind())?;
                }
                Action::Using(using) => self.use_lexer(py, using, pos, stop)?,
                Action::Call(call) => {
                    let found = if by_python {
                        python_match(rule)?.unbind()
                    } else {
                        let groups = ready.programs[index as usize].as_ref().unwrap().groups;
                        let groups = (1..=groups).map(|number| self.scratch.group(number));
                        let found = Match {
                            text: self.text.clone_ref(py),
                            matcher: rule.matcher.clone_ref(py),
                            pos,
                            limit: extended.then_some(end),
                            spans: std::iter::once(Some((pos, stop))).chain(groups).collect(),
                        };
                        Py::new(py, found)?.into_any()
                    };
                    self.start(py, call.clone_ref(py), found)?;
                }
            }
        }
    }

    /// What the function returned by `using()` does.
    fn use_lexer(&mut self, py: Python<'_>, using: &Using, from: usize, to: usize) -> PyResult<()> {
        let depth = self.depth + 1;
        if depth > MAX_DEPTH {
            return Err(PyRecursionError::new_err("maximum recursion depth exceeded"));
        }
        let options = using.options.bind(py);
        if using.other.is_none() && options.is_empty() && self.plain {
            let table = self.table.get();
            let ids: Option<Vec<u32>> = using.stack.iter().map(|name| table.names.get(name).copied()).collect();
            if let Some(stack) = ids.filter(|ids| !ids.is_empty()) {
                let text = self.substring(py, from, to)?.cast_into::<PyString>()?;
                let stream = Stream {
                    stack,
                    plain: true,
                    depth,
                    ..Stream::empty(
                        self.table.clone_ref(py),
                        self.lexer.clone_ref(py),
                        text.unbind(),
                        self.buffer.slice(from, to),
                    )
                };
                self.source = Some(Source::Lexer(Box::new(stream), from));
                return Ok(());
            }
        }
        let lexer = if using.other.is_none() && options.is_empty() {
            self.lexer.bind(py).clone()
        } else {
            let all = PyDict::new(py);
            all.update(self.lexer.bind(py).getattr("options")?.cast::<PyMapping>()?)?;
            all.update(options.as_mapping())?;
            match &using.other {
                Some(class) => class.bind(py).call((), Some(&all))?,
                None => self.lexer.bind(py).getattr("__class__")?.call((), Some(&all))?,
            }
        };
        let text = self.substring(py, from, to)?;
        let items = lexer.call_method("get_tokens_unprocessed", (text,), Some(using.arguments.bind(py)))?;
        self.source = Some(match items.cast::<Stream>() {
            Ok(stream) => Source::Lexer(Box::new(Stream { depth, ..Stream::take(stream) }), from),
            Err(_) => Source::Foreign(items.try_iter()?.unbind(), from),
        });
        Ok(())
    }

    /// Moves it out of its Python object.
    pub fn take(stream: &Bound<'_, Stream>) -> Self {
        let py = stream.py();
        let mut stream = stream.borrow_mut();
        let (table, lexer) = (stream.table.clone_ref(py), stream.lexer.clone_ref(py));
        let nothing = Stream::empty(table, lexer, stream.text.clone_ref(py), Buffer::Ascii(vec![]));
        std::mem::replace(&mut *stream, nothing)
    }

    fn empty(table: Py<Table>, lexer: Py<PyAny>, text: Py<PyString>, buffer: Buffer) -> Self {
        Self {
            table,
            lexer,
            text,
            pos: 0,
            end: buffer.len(),
            buffer,
            stack: vec![],
            context: None,
            current: None,
            source: None,
            prepared: None,
            plain: false,
            scratch: Scratch::default(),
            recolor: None,
            depth: 0,
            done: false,
        }
    }

    fn start(&mut self, py: Python<'_>, call: Py<PyAny>, found: Py<PyAny>) -> PyResult<()> {
        let items = match &self.context {
            Some(context) => {
                self.write_context(py)?;
                call.bind(py).call1((&self.lexer, found, context))?
            }
            None => call.bind(py).call1((&self.lexer, found))?,
        };
        self.source = Some(Source::Callback(items.try_iter()?.unbind()));
        Ok(())
    }
}

/// The items of a tuple, or of any iterable, of N.
pub fn unpack<'py, const N: usize>(item: &Bound<'py, PyAny>) -> PyResult<[Bound<'py, PyAny>; N]> {
    let items: Vec<_> = match item.cast::<PyTuple>() {
        Ok(tuple) => tuple.iter().collect(),
        Err(_) => item.try_iter()?.collect::<PyResult<_>>()?,
    };
    let error = |items: Vec<_>| {
        PyValueError::new_err(match items.len() {
            few if few < N => format!("not enough values to unpack (expected {N}, got {few})"),
            _ => format!("too many values to unpack (expected {N})"),
        })
    };
    items.try_into().map_err(error)
}

/// An (index, type, value) item moved by `offset`.
fn shift(item: &Bound<'_, PyAny>, offset: usize) -> PyResult<Py<PyAny>> {
    let [index, kind, value] = unpack(item)?;
    Ok((index.add(offset)?, kind, value).into_pyobject(item.py())?.into_any().unbind())
}

pub fn substring<'py>(text: &Bound<'py, PyString>, from: usize, to: usize) -> PyResult<Bound<'py, PyAny>> {
    // SAFETY: the text is a str, and the call checks the range.
    unsafe {
        let part = pyo3::ffi::PyUnicode_Substring(text.as_ptr(), from as isize, to as isize);
        Bound::from_owned_ptr_or_err(text.py(), part)
    }
}

#[pymethods]
impl Stream {
    fn __iter__(this: PyRef<'_, Self>) -> PyRef<'_, Self> {
        this
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        match self.step(py)? {
            Item::End => Ok(None),
            Item::Typed(kind, from, to) => {
                let value = self.substring(py, from, to)?;
                Ok(Some((from, kind, value).into_pyobject(py)?.into_any()))
            }
            Item::Token(token, from, to) => {
                let kind = &self.table.get().tokens[token as usize];
                let value = self.substring(py, from, to)?;
                Ok(Some((from, kind, value).into_pyobject(py)?.into_any()))
            }
            Item::Foreign(item) => Ok(Some(item.into_bound(py))),
        }
    }

    /// Give tokens of type `kind` the type `to` if their text is in `words`.
    fn recolor(mut this: PyRefMut<'_, Self>, kind: Py<PyAny>, words: Py<PyAny>, to: Py<PyAny>) -> PyRefMut<'_, Self> {
        this.recolor = Some(Recolor { from: kind, words, to });
        this
    }
}

pub enum Unread {
    /// get_tokens_unprocessed() is called for the first item.
    Lexer(Py<PyAny>, Py<PyAny>),
    Stream(Box<Stream>),
    Items(Py<PyIterator>),
}

impl Unread {
    pub fn open(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Self::Lexer(lexer, text) = self {
            let items = lexer.bind(py).call_method1("get_tokens_unprocessed", (&*text,))?;
            *self = match items.cast::<Stream>() {
                Ok(stream) => Self::Stream(Box::new(Stream::take(stream))),
                Err(_) => Self::Items(items.try_iter()?.unbind()),
            };
        }
        Ok(())
    }
}

/// The (type, value) pairs of `Lexer.get_tokens`.
#[pyclass(module = "pygfast._native")]
pub struct Pairs {
    /// `None` once something else reads it, or after an exception.
    pub source: Option<Unread>,
}

#[pymethods]
impl Pairs {
    #[new]
    fn new(lexer: Py<PyAny>, text: Py<PyAny>) -> Self {
        Self { source: Some(Unread::Lexer(lexer, text)) }
    }

    fn __iter__(this: PyRef<'_, Self>) -> PyRef<'_, Self> {
        this
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some(mut source) = self.source.take() else { return Ok(None) };
        source.open(py)?;
        let pair = match &mut source {
            Unread::Stream(stream) => match stream.step(py)? {
                Item::End => return Ok(None),
                Item::Token(token, from, to) => {
                    (&stream.table.get().tokens[token as usize], stream.substring(py, from, to)?).into_pyobject(py)?
                }
                Item::Typed(kind, from, to) => (kind, stream.substring(py, from, to)?).into_pyobject(py)?,
                Item::Foreign(item) => last_two(item.bind(py))?.into_pyobject(py)?,
            },
            Unread::Items(items) => match items.bind(py).clone().next() {
                None => return Ok(None),
                Some(item) => last_two(&item?)?.into_pyobject(py)?,
            },
            Unread::Lexer(..) => unreachable!(),
        };
        self.source = Some(source);
        Ok(Some(pair.into_any()))
    }
}

/// The type and value of an (index, type, value) item.
pub fn last_two<'py>(item: &Bound<'py, PyAny>) -> PyResult<(Bound<'py, PyAny>, Bound<'py, PyAny>)> {
    let [_, kind, value] = unpack(item)?;
    Ok((kind, value))
}

/// A token stream, or `None` if the text is left to Pygments.
#[pyfunction]
#[pyo3(signature = (table, lexer, text, stack, plain=false, context=None))]
pub fn stream(
    py: Python<'_>,
    table: Py<Table>,
    lexer: Py<PyAny>,
    text: Bound<'_, PyString>,
    stack: Bound<'_, PyAny>,
    plain: bool,
    context: Option<Py<PyAny>>,
) -> PyResult<Option<Stream>> {
    let Some(buffer) = Buffer::new(py, &text)? else { return Ok(None) };
    let mut ids = vec![];
    for name in stack.try_iter()? {
        let Some(&id) = name?.extract::<&str>().ok().and_then(|name| table.get().names.get(name)) else {
            return Ok(None); // Pygments raises the exception
        };
        ids.push(id);
    }
    if ids.is_empty() {
        return Ok(None);
    }
    let mut stream = Stream { stack: ids, plain, context, ..Stream::empty(table, lexer, text.unbind(), buffer) };
    stream.read_context(py)?;
    Ok(Some(stream))
}

/// The tokens of `JsonLexer`, or `None` if the text is left to Pygments.
#[pyfunction]
pub fn json_stream(
    py: Python<'_>,
    table: Py<Table>,
    lexer: Py<PyAny>,
    text: Bound<'_, PyString>,
) -> PyResult<Option<Stream>> {
    let Some(buffer) = Buffer::new(py, &text)? else { return Ok(None) };
    let tokens = match &buffer {
        Buffer::Ascii(text) => json::tokens(&text[..], text.len()),
        Buffer::Wide(text) => json::tokens(&text[..], text.len()),
    };
    Ok(Some(Stream { prepared: Some((tokens, 0)), ..Stream::empty(table, lexer, text.unbind(), buffer) }))
}
