//! A lexer's processed `_tokens` in native form.
use crate::parse;
use crate::program::{CLASSES, Program, first_allows_class};
use crate::unicode;
use pyo3::exceptions::PyKeyError;
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList, PyString, PyTuple};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// Code points, lone surrogates included.
fn code_points(text: &Bound<'_, PyString>) -> PyResult<Vec<u32>> {
    if let Ok(text) = text.to_str() {
        return Ok(text.chars().map(u32::from).collect());
    }
    let bytes: Vec<u8> = text.call_method1("encode", ("utf-32-le", "surrogatepass"))?.extract()?;
    Ok(bytes.as_chunks().0.iter().map(|c| u32::from_le_bytes(*c)).collect())
}

fn parse_regex(py: Python<'_>, pattern: &Bound<'_, PyString>, flags: u32) -> PyResult<Option<parse::Parsed>> {
    let text = code_points(pattern)?;
    let mut failed = None;
    let mut load = |c| unicode::load(py, c).map_err(|error| failed = Some(error)).ok();
    let parsed = parse::parse(&text, flags, &mut load);
    failed.map_or(Ok(parsed), Err)
}

/// Stands in for `re.compile(pattern, flags).match` in a token table. Python's
/// pattern is only compiled if something asks for it.
#[pyclass(frozen, module = "pygfast._native")]
pub struct Matcher {
    pattern: Py<PyString>,
    flags: u32,
    method: OnceLock<Py<PyAny>>,
    /// Without and with groups.
    programs: [OnceLock<Option<Arc<Program>>>; 2],
}

impl Matcher {
    pub fn new(pattern: Py<PyString>, flags: u32) -> Self {
        Self { pattern, flags, method: OnceLock::new(), programs: [OnceLock::new(), OnceLock::new()] }
    }

    pub fn method<'py>(&self, py: Python<'py>) -> PyResult<&Bound<'py, PyAny>> {
        if self.method.get().is_none() {
            let re = py.import("re")?;
            let compiled = re.call_method1("compile", (&self.pattern, self.flags))?;
            let _ = self.method.set(compiled.getattr("match")?.unbind());
        }
        Ok(self.method.get().unwrap().bind(py))
    }

    pub fn program(&self, py: Python<'_>, captures: bool) -> PyResult<Option<Arc<Program>>> {
        let cell = &self.programs[captures as usize];
        if let Some(program) = cell.get() {
            return Ok(program.clone());
        }
        let program = parse_regex(py, self.pattern.bind(py), self.flags)?
            .and_then(|parsed| Program::new(&parsed.node, parsed.groups, captures))
            .map(Arc::new);
        Ok(cell.get_or_init(|| program).clone())
    }
}

#[pymethods]
impl Matcher {
    #[pyo3(signature = (*args))]
    fn __call__<'py>(&self, py: Python<'py>, args: &Bound<'py, PyTuple>) -> PyResult<Bound<'py, PyAny>> {
        self.method(py)?.call1(args)
    }

    /// The `re.Pattern`, as on the method this stands in for.
    #[getter(__self__)]
    fn compiled<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.method(py)?.getattr("__self__")
    }
}

/// A `Matcher`, or `None` if `re.compile` has to look at the pattern.
#[pyfunction]
pub fn matcher(py: Python<'_>, pattern: Bound<'_, PyAny>, flags: u32) -> PyResult<Option<Matcher>> {
    let Ok(pattern) = pattern.cast_into_exact::<PyString>() else { return Ok(None) };
    let flags = flags | parse::UNICODE;
    match parse_regex(py, &pattern, flags)? {
        Some(parsed) if !parsed.warns => Ok(Some(Matcher::new(pattern.unbind(), flags))),
        _ => Ok(None),
    }
}

/// `using()`: another lexer for part of the text.
pub struct Using {
    /// `None` for `this`.
    pub other: Option<Py<PyAny>>,
    pub options: Py<PyDict>,
    /// The `stack` argument, or no argument.
    pub arguments: Py<PyDict>,
    /// The states in `arguments`.
    pub stack: Vec<String>,
}

pub enum GroupAction {
    Skip,
    Token(u32),
    Using(Using),
    Call(Py<PyAny>),
}

pub enum Action {
    None,
    Token(u32),
    Groups(Vec<GroupAction>),
    Using(Using),
    Call(Py<PyAny>),
}

#[derive(Clone, Copy)]
pub enum Move {
    Push(u32),
    Pop(usize),
    Again,
}

pub struct Rule {
    /// The callable from the table, given to Python callbacks' matches.
    pub method: Py<PyAny>,
    pub matcher: Py<Matcher>,
    pub action: Action,
    /// The action as it is in the table.
    pub original: Py<PyAny>,
    pub moves: Vec<Move>,
}

pub struct State {
    pub name: String,
    /// `None` if the table has no such state.
    rules: Option<Vec<Rule>>,
    ready: OnceLock<Ready>,
}

/// A state's programs, and which rules can match for each next character.
pub struct Ready {
    /// `None`: Python's `re` runs this rule.
    pub programs: Vec<Option<Arc<Program>>>,
    classes: [u16; CLASSES],
    lists: Vec<Vec<u16>>,
}

impl Ready {
    #[inline(always)]
    pub fn rules_for(&self, class: usize) -> &[u16] {
        &self.lists[self.classes[class] as usize]
    }
}

impl State {
    pub fn rules(&self) -> PyResult<&[Rule]> {
        self.rules.as_deref().ok_or_else(|| PyKeyError::new_err(self.name.clone()))
    }

    pub fn ready(&self, py: Python<'_>) -> PyResult<&Ready> {
        if let Some(ready) = self.ready.get() {
            return Ok(ready);
        }
        let mut programs = vec![];
        for rule in self.rules()? {
            let captures = matches!(rule.action, Action::Groups(_) | Action::Call(_));
            let program = rule.matcher.get().program(py, captures)?;
            programs.push(program.filter(|program| match &rule.action {
                Action::Groups(actions) => actions.len() <= program.groups,
                _ => true,
            }));
        }
        let mut lists: Vec<Vec<u16>> = vec![];
        let mut classes = [0; CLASSES];
        for (class, entry) in classes.iter_mut().enumerate() {
            let suits = |(i, program): (usize, &Option<Arc<Program>>)| {
                program.as_ref().is_none_or(|program| first_allows_class(&program.first, class)).then_some(i as u16)
            };
            let list: Vec<u16> = programs.iter().enumerate().filter_map(suits).collect();
            *entry = lists.iter().position(|known| *known == list).unwrap_or_else(|| {
                lists.push(list);
                lists.len() - 1
            }) as u16;
        }
        Ok(self.ready.get_or_init(|| Ready { programs, classes, lists }))
    }
}

/// Things from Pygments and `re` the table needs to recognise.
#[pyclass(frozen, module = "pygfast._native")]
pub struct Pygments {
    token_type: Py<PyAny>,
    pattern_type: Py<PyAny>,
    /// The code object of the function `bygroups()` returns.
    bygroups: Py<PyAny>,
    /// The same for `using(this)` and `using(SomeLexer)`.
    using_this: Py<PyAny>,
    using_other: Py<PyAny>,
    pub pseudo_match: Py<PyAny>,
    error: Py<PyAny>,
    /// The token for a newline no rule matches: in a RegexLexer, in an
    /// ExtendedRegexLexer.
    newline: Py<PyAny>,
    extended_newline: Py<PyAny>,
}

#[pymethods]
impl Pygments {
    #[new]
    fn new(
        token_type: Py<PyAny>,
        pattern_type: Py<PyAny>,
        bygroups: Py<PyAny>,
        using_this: Py<PyAny>,
        using_other: Py<PyAny>,
        pseudo_match: Py<PyAny>,
        error: Py<PyAny>,
        newline: Py<PyAny>,
        extended_newline: Py<PyAny>,
    ) -> Self {
        Self {
            token_type,
            pattern_type,
            bygroups,
            using_this,
            using_other,
            pseudo_match,
            error,
            newline,
            extended_newline,
        }
    }
}

#[pyclass(frozen, module = "pygfast._native")]
pub struct Table {
    pub states: Vec<State>,
    pub names: HashMap<String, u32>,
    pub tokens: Vec<Py<PyAny>>,
    pub pygments: Py<Pygments>,
}

pub const ERROR: u32 = 0;
pub const NEWLINE: u32 = 1;
pub const EXTENDED_NEWLINE: u32 = 2;

struct Builder<'a, 'py> {
    pygments: &'a Pygments,
    states: Vec<State>,
    names: HashMap<String, u32>,
    tokens: Vec<Py<PyAny>>,
    token_index: HashMap<usize, u32>,
    py: Python<'py>,
}

impl<'py> Builder<'_, 'py> {
    fn state(&mut self, name: &str) -> u32 {
        if let Some(&index) = self.names.get(name) {
            return index;
        }
        let index = self.states.len() as u32;
        self.states.push(State { name: name.to_owned(), rules: None, ready: OnceLock::new() });
        self.names.insert(name.to_owned(), index);
        index
    }

    fn token(&mut self, token: &Bound<'py, PyAny>) -> u32 {
        *self.token_index.entry(token.as_ptr() as usize).or_insert_with(|| {
            self.tokens.push(token.clone().unbind());
            self.tokens.len() as u32 - 1
        })
    }

    fn is_token(&self, value: &Bound<'py, PyAny>) -> bool {
        value.get_type().is(&self.pygments.token_type)
    }

    fn using(&self, action: &Bound<'py, PyAny>) -> PyResult<Option<Using>> {
        let Some(code) = action.getattr_opt("__code__")? else { return Ok(None) };
        let this = code.is(&self.pygments.using_this);
        if !this && !code.is(&self.pygments.using_other) {
            return Ok(None);
        }
        let names: Vec<String> = code.getattr("co_freevars")?.extract()?;
        let cells = action.getattr("__closure__")?;
        let variable = |name: &str| {
            let place = names.iter().position(|n| n == name);
            let place = place.ok_or_else(|| PyKeyError::new_err(name.to_owned()))?;
            cells.get_item(place)?.getattr("cell_contents")
        };
        let arguments = variable("gt_kwargs")?.cast_into::<PyDict>()?;
        let stack = match arguments.get_item("stack")? {
            Some(names) => names.extract()?,
            None => vec!["root".to_owned()],
        };
        Ok(Some(Using {
            other: if this { None } else { Some(variable("_other")?.unbind()) },
            options: variable("kwargs")?.cast_into::<PyDict>()?.unbind(),
            arguments: arguments.unbind(),
            stack,
        }))
    }

    fn action(&mut self, action: &Bound<'py, PyAny>) -> PyResult<Action> {
        if action.is_none() {
            return Ok(Action::None);
        }
        if self.is_token(action) {
            return Ok(Action::Token(self.token(action)));
        }
        let code = action.getattr_opt("__code__")?;
        if code.is_some_and(|code| code.is(&self.pygments.bygroups)) {
            let cell = action.getattr("__closure__")?.get_item(0)?;
            let mut groups = vec![];
            for item in cell.getattr("cell_contents")?.cast_into::<PyTuple>()? {
                groups.push(if item.is_none() {
                    GroupAction::Skip
                } else if self.is_token(&item) {
                    GroupAction::Token(self.token(&item))
                } else if let Some(using) = self.using(&item)? {
                    GroupAction::Using(using)
                } else {
                    GroupAction::Call(item.unbind())
                });
            }
            return Ok(Action::Groups(groups));
        }
        if let Some(using) = self.using(action)? {
            return Ok(Action::Using(using));
        }
        Ok(Action::Call(action.clone().unbind()))
    }

    /// The outer `None` is for something Pygments would not produce.
    fn moves(&mut self, new_state: &Bound<'py, PyAny>) -> PyResult<Option<Vec<Move>>> {
        if new_state.is_none() {
            return Ok(Some(vec![]));
        }
        if let Ok(names) = new_state.cast::<PyTuple>() {
            let mut moves = vec![];
            for name in names {
                let Ok(name) = name.extract::<String>() else { return Ok(None) };
                moves.push(match name.as_str() {
                    "#pop" => Move::Pop(1),
                    "#push" => Move::Again,
                    _ => Move::Push(self.state(&name)),
                });
            }
            return Ok(Some(moves));
        }
        if let Ok(count) = new_state.extract::<i64>() {
            return Ok((count < 0).then(|| vec![Move::Pop(count.unsigned_abs() as usize)]));
        }
        let again = new_state.extract::<String>().is_ok_and(|name| name == "#push");
        Ok(again.then(|| vec![Move::Again]))
    }

    fn rule(&mut self, rule: &Bound<'py, PyAny>) -> PyResult<Option<Rule>> {
        let Ok((method, action, new_state)) =
            rule.extract::<(Bound<'py, PyAny>, Bound<'py, PyAny>, Bound<'py, PyAny>)>()
        else {
            return Ok(None);
        };
        let matcher = match method.cast::<Matcher>() {
            Ok(matcher) => matcher.clone().unbind(),
            Err(_) => {
                let Some(pattern) = method.getattr_opt("__self__")? else { return Ok(None) };
                let is_match = method.getattr("__name__")?.extract::<String>()? == "match";
                if !is_match || !pattern.get_type().is(&self.pygments.pattern_type) {
                    return Ok(None);
                }
                let Ok(source) = pattern.getattr("pattern")?.cast_into_exact::<PyString>() else { return Ok(None) };
                Py::new(self.py, Matcher::new(source.unbind(), pattern.getattr("flags")?.extract()?))?
            }
        };
        let original = action.clone().unbind();
        let action = self.action(&action)?;
        let Some(moves) = self.moves(&new_state)? else { return Ok(None) };
        Ok(Some(Rule { method: method.unbind(), matcher, action, original, moves }))
    }
}

/// The native form of `_tokens`, or `None` if it holds something unknown.
#[pyfunction]
pub fn table(py: Python<'_>, tokens: Bound<'_, PyDict>, pygments: Py<Pygments>) -> PyResult<Option<Table>> {
    let mut b = Builder {
        pygments: pygments.get(),
        states: vec![],
        names: HashMap::new(),
        tokens: vec![],
        token_index: HashMap::new(),
        py,
    };
    let known = pygments.get();
    for token in [&known.error, &known.newline, &known.extended_newline] {
        // Always at these places, even if two are the same token.
        b.tokens.push(token.clone_ref(py));
    }
    for (i, token) in [&known.error, &known.newline].iter().enumerate() {
        b.token_index.insert(token.as_ptr() as usize, i as u32);
    }
    for (name, list) in tokens.iter() {
        let (Ok(name), Ok(list)) = (name.extract::<String>(), list.cast::<PyList>()) else { return Ok(None) };
        let mut rules = vec![];
        for rule in list {
            let Some(rule) = b.rule(&rule)? else { return Ok(None) };
            rules.push(rule);
        }
        if rules.len() > u16::MAX as usize {
            return Ok(None);
        }
        let index = b.state(&name);
        b.states[index as usize].rules = Some(rules);
    }
    b.state("root");
    let Builder { states, names, tokens, .. } = b;
    Ok(Some(Table { states, names, tokens, pygments }))
}

/// A table of token types only, for lexers that are not regex lexers.
#[pyfunction]
pub fn token_table(tokens: Vec<Py<PyAny>>, pygments: Py<Pygments>) -> Table {
    Table { states: vec![], names: HashMap::new(), tokens, pygments }
}
