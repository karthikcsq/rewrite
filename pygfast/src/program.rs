//! Turns a parsed pattern into instructions and runs them.
//!
//! It is a backtracking matcher, as Python's is, so that it finds the same
//! match and groups. It is faster because it looks at the next character before
//! it tries a branch, and gives up positions that cannot work without a retry.
use crate::parse::{At, MANY, Node, Set};
use crate::unicode;
use pyo3::prelude::*;

/// Text as code points. Two types, so that ASCII text needs one byte each.
pub trait Text: Copy {
    fn at(self, i: usize) -> u32;
}

impl Text for &[u8] {
    #[inline(always)]
    fn at(self, i: usize) -> u32 {
        self[i] as u32
    }
}

impl Text for &[u32] {
    #[inline(always)]
    fn at(self, i: usize) -> u32 {
        self[i]
    }
}

/// The characters a match can start with. Never misses one.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct First {
    pub ascii: u128,
    /// Any character above ASCII.
    pub wide: bool,
    /// It can match without looking at a character, so anything goes.
    pub empty: bool,
}

impl First {
    const NONE: First = First { ascii: 0, wide: false, empty: false };
    pub const EMPTY: First = First { ascii: !0, wide: true, empty: true };

    fn or(self, other: First) -> First {
        First { ascii: self.ascii | other.ascii, wide: self.wide | other.wide, empty: self.empty | other.empty }
    }

    fn of_set(set: &Set) -> First {
        First { ascii: set.ascii, wide: set.may_be_wide(), empty: false }
    }

    fn of_char(c: u32) -> First {
        First { ascii: if c < 128 { 1 << c } else { 0 }, wide: c >= 128, empty: false }
    }

    #[inline(always)]
    fn allows<T: Text>(&self, text: T, at: usize, end: usize) -> bool {
        if at >= end {
            return self.empty;
        }
        let c = text.at(at);
        if c < 128 { self.ascii >> c & 1 != 0 } else { self.wide }
    }
}

/// Table index for the next character: ASCII, above ASCII, or no character.
pub const CLASSES: usize = 130;

#[inline(always)]
pub fn class_at<T: Text>(text: T, at: usize, end: usize) -> usize {
    if at < end { (text.at(at) as usize).min(128) } else { 129 }
}

pub fn first_allows_class(first: &First, class: usize) -> bool {
    match class {
        0..128 => first.ascii >> class & 1 != 0,
        128 => first.wide,
        _ => first.empty,
    }
}

#[derive(Clone, Debug)]
enum Inst {
    Char(u32),
    Str(Box<[u32]>),
    Set(u32),
    Any,
    AnyLine,
    Jump(u32),
    /// Try the first, then the second.
    Split(u32, u32),
    /// The next instruction if the next character suits it, with the target
    /// as the second choice. Else the target.
    Enter(u32, u32),
    /// One target per class of the next character.
    Switch(Box<[u32; CLASSES]>),
    Repeat(u32),
    Save(u32),
    /// Forget the position in a loop register.
    Clear(u32),
    /// Leave the loop if the last round did not move, else note the position.
    Moved(u32, u32),
    At(At),
    /// (negate, characters to step back, instruction after it)
    Look(bool, u32, u32),
    BackRef(u32, bool),
    /// (group, instruction if it did not match)
    Cond(u32, u32),
    Match,
    Fail,
}

#[derive(Debug)]
enum What {
    Set(Set),
    Char(u32),
    Line,
    All,
}

/// Repeats of one character.
#[derive(Debug)]
struct Repeat {
    what: What,
    min: u32,
    max: u32,
    greedy: bool,
    /// What can come next.
    follow: First,
    /// Only the longest run can work.
    longest: bool,
}

#[derive(Debug)]
pub struct Program {
    code: Vec<Inst>,
    sets: Vec<Set>,
    firsts: Vec<First>,
    repeats: Vec<Repeat>,
    slots: usize,
    registers: usize,
    pub first: First,
    pub groups: usize,
}

const NONE: u32 = u32::MAX;
const TOO_LONG: usize = 60_000;

struct Compiler {
    code: Vec<Inst>,
    sets: Vec<Set>,
    firsts: Vec<First>,
    repeats: Vec<Repeat>,
    registers: usize,
    /// Groups whose position is needed.
    wanted: Vec<bool>,
}

fn mark_used(node: &Node, used: &mut [bool]) {
    match node {
        Node::BackRef { group, .. } => used[*group] = true,
        Node::Cond { group, yes, no } => {
            used[*group] = true;
            mark_used(yes, used);
            mark_used(no, used);
        }
        Node::Seq(items) | Node::Alt(items) => items.iter().for_each(|item| mark_used(item, used)),
        Node::Repeat { body, .. } | Node::Group(_, body) | Node::Look { body, .. } => mark_used(body, used),
        _ => {}
    }
}

/// Least and most characters it can match.
fn width(node: &Node) -> (u32, u32) {
    match node {
        Node::Char(_) | Node::Set(_) | Node::Any(_) => (1, 1),
        Node::Seq(items) => {
            items.iter().map(width).fold((0, 0), |a, b| (a.0.saturating_add(b.0), a.1.saturating_add(b.1)))
        }
        Node::Alt(items) => items.iter().map(width).fold((MANY, 0), |a, b| (a.0.min(b.0), a.1.max(b.1))),
        Node::Repeat { min, max, body, .. } => {
            let (low, high) = width(body);
            (low.saturating_mul(*min), high.saturating_mul(*max))
        }
        Node::Group(_, body) => width(body),
        Node::Look { .. } | Node::At(_) => (0, 0),
        Node::BackRef { .. } => (0, MANY),
        Node::Cond { yes, no, .. } => {
            let (a, b) = (width(yes), width(no));
            (a.0.min(b.0), a.1.max(b.1))
        }
    }
}

fn first(node: &Node) -> First {
    match node {
        Node::Char(c) => First::of_char(*c),
        Node::Set(set) => First::of_set(set),
        Node::Any(newline) => First { ascii: if *newline { !0 } else { !(1 << 10) }, wide: true, empty: false },
        Node::Seq(items) => {
            let mut all = First::NONE;
            for item in items {
                match item {
                    Node::At(_) => continue,
                    Node::Look { .. } => continue,
                    // Something optional: what follows it counts too.
                    Node::Repeat { min: 0, body, .. } => {
                        all = all.or(first(body));
                        if all.empty {
                            return First::EMPTY;
                        }
                    }
                    _ => {
                        let next = first(item);
                        return if next.empty { First::EMPTY } else { all.or(next) };
                    }
                }
            }
            First::EMPTY
        }
        Node::Alt(items) => items.iter().map(first).fold(First::NONE, First::or),
        Node::Repeat { min: 0, .. } => First::EMPTY,
        Node::Repeat { body, .. } | Node::Group(_, body) => first(body),
        Node::Look { .. } | Node::At(_) | Node::BackRef { .. } => First::EMPTY,
        Node::Cond { yes, no, .. } => first(yes).or(first(no)),
    }
}

impl Program {
    /// `None` if it would be too large. Without `captures`, groups are only
    /// tracked where the pattern itself refers to them.
    pub fn new(node: &Node, groups: usize, captures: bool) -> Option<Self> {
        let mut wanted = vec![captures; groups + 1];
        mark_used(node, &mut wanted);
        let slots = if wanted[1..].contains(&true) { 2 * (groups + 1) } else { 0 };
        let mut c = Compiler { code: vec![], sets: vec![], firsts: vec![], repeats: vec![], registers: 0, wanted };
        c.emit(node)?;
        c.code.push(Inst::Match);
        c.look_ahead();
        let Compiler { code, sets, firsts, repeats, registers, .. } = c;
        Some(Self { code, sets, firsts, repeats, slots, registers, first: first(node), groups })
    }
}

impl Compiler {
    fn here(&self) -> u32 {
        self.code.len() as u32
    }

    fn first(&mut self, first: First) -> u32 {
        self.firsts.push(first);
        self.firsts.len() as u32 - 1
    }

    fn emit(&mut self, node: &Node) -> Option<()> {
        if self.code.len() > TOO_LONG {
            return None;
        }
        match node {
            Node::Char(c) => self.code.push(Inst::Char(*c)),
            Node::Set(set) => {
                let index = self.sets.iter().position(|s| s == set).unwrap_or_else(|| {
                    self.sets.push(set.clone());
                    self.sets.len() - 1
                });
                self.code.push(Inst::Set(index as u32));
            }
            Node::Any(newline) => self.code.push(if *newline { Inst::Any } else { Inst::AnyLine }),
            Node::Seq(items) => {
                let mut i = 0;
                while i < items.len() {
                    let run: Box<[u32]> = items[i..]
                        .iter()
                        .map_while(|item| if let Node::Char(c) = item { Some(*c) } else { None })
                        .collect();
                    if run.len() > 1 {
                        i += run.len();
                        self.code.push(Inst::Str(run));
                    } else {
                        self.emit(&items[i])?;
                        i += 1;
                    }
                }
            }
            Node::Alt(items) => self.alternatives(items)?,
            Node::Repeat { min, max, greedy, body } => self.repeat(*min, *max, *greedy, body)?,
            Node::Group(number, body) => {
                let wanted = self.wanted[*number];
                if wanted {
                    self.code.push(Inst::Save(2 * *number as u32));
                }
                self.emit(body)?;
                if wanted {
                    self.code.push(Inst::Save(2 * *number as u32 + 1));
                }
            }
            Node::Look { behind, negate, body } => {
                let back = if *behind {
                    let (low, high) = width(body);
                    if low != high {
                        return None;
                    }
                    low
                } else {
                    0
                };
                let at = self.code.len();
                self.code.push(Inst::Fail);
                self.emit(body)?;
                self.code.push(Inst::Match);
                self.code[at] = Inst::Look(*negate, back, self.here());
            }
            Node::At(at) => self.code.push(Inst::At(*at)),
            Node::BackRef { group, ignore_case } => self.code.push(Inst::BackRef(*group as u32, *ignore_case)),
            Node::Cond { group, yes, no } => {
                let at = self.code.len();
                self.code.push(Inst::Fail);
                self.emit(yes)?;
                let jump = self.code.len();
                self.code.push(Inst::Fail);
                self.code[at] = Inst::Cond(*group as u32, self.here());
                self.emit(no)?;
                self.code[jump] = Inst::Jump(self.here());
            }
        }
        Some(())
    }

    fn alternatives(&mut self, items: &[Node]) -> Option<()> {
        let switch = self.code.len();
        self.code.push(Inst::Fail);
        let mut starts = Vec::with_capacity(items.len());
        let mut jumps = Vec::with_capacity(items.len());
        for item in items {
            starts.push(self.here());
            self.emit(item)?;
            jumps.push(self.code.len());
            self.code.push(Inst::Fail);
        }
        let fail = self.here();
        self.code.push(Inst::Fail);
        // For each class of next character, the alternatives worth trying.
        let mut suited: Vec<Vec<u32>> = vec![vec![]; CLASSES];
        for (item, start) in items.iter().zip(&starts) {
            let first = first(item);
            for (class, list) in suited.iter_mut().enumerate() {
                if first_allows_class(&first, class) {
                    list.push(*start);
                }
            }
        }
        let mut targets = Box::new([fail; CLASSES]);
        let mut chains: Vec<(&[u32], u32)> = vec![];
        for (class, list) in suited.iter().enumerate() {
            targets[class] = match &list[..] {
                [] => fail,
                [only] => *only,
                _ => match chains.iter().find(|(known, _)| *known == &list[..]) {
                    Some((_, target)) => *target,
                    None => {
                        let target = self.here();
                        for start in &list[..list.len() - 1] {
                            self.code.push(Inst::Split(*start, self.here() + 1));
                        }
                        self.code.push(Inst::Jump(*list.last().unwrap()));
                        chains.push((list, target));
                        target
                    }
                },
            };
        }
        self.code[switch] = Inst::Switch(targets);
        let end = self.here();
        for jump in jumps {
            self.code[jump] = Inst::Jump(end);
        }
        Some(())
    }

    fn repeat(&mut self, min: u32, max: u32, greedy: bool, mut body: &Node) -> Option<()> {
        while let Node::Seq(items) = body {
            match &items[..] {
                [only] => body = only,
                _ => break,
            }
        }
        let what = match body {
            Node::Char(c) => Some(What::Char(*c)),
            Node::Set(set) => Some(What::Set(set.clone())),
            Node::Any(true) => Some(What::All),
            Node::Any(false) => Some(What::Line),
            _ => None,
        };
        if let Some(what) = what {
            self.repeats.push(Repeat { what, min, max, greedy, follow: First::EMPTY, longest: false });
            self.code.push(Inst::Repeat(self.repeats.len() as u32 - 1));
            return Some(());
        }
        for _ in 0..min {
            self.emit(body)?;
        }
        if max == min {
            return Some(());
        }
        // Python tries an empty round once, then goes on after the loop.
        let register = if width(body).0 == 0 {
            self.registers += 1;
            self.code.push(Inst::Clear(self.registers as u32 - 1));
            Some(self.registers as u32 - 1)
        } else {
            None
        };
        let first = first(body);
        let first = self.first(first);
        let rounds = if max == MANY { 1 } else { max - min };
        let mut exits = vec![];
        let start = self.here();
        for _ in 0..rounds {
            let at = self.code.len();
            if greedy {
                if let Some(register) = register {
                    self.code.push(Inst::Moved(register, NONE));
                    exits.push(at);
                }
                exits.push(self.code.len());
                self.code.push(Inst::Enter(first, NONE));
            } else {
                exits.push(at);
                self.code.push(Inst::Split(NONE, at as u32 + 1));
                if let Some(register) = register {
                    self.code.push(Inst::Moved(register, at as u32 + 3));
                    self.code.push(Inst::Jump(at as u32 + 4));
                    self.code.push(Inst::Fail);
                }
            }
            self.emit(body)?;
        }
        if max == MANY {
            self.code.push(Inst::Jump(start));
        }
        let end = self.here();
        for exit in exits {
            match &mut self.code[exit] {
                Inst::Moved(_, to) | Inst::Enter(_, to) | Inst::Split(to, _) => *to = end,
                _ => unreachable!(),
            }
        }
        Some(())
    }

    /// Finds what can follow each one-character repeat.
    fn look_ahead(&mut self) {
        for at in 0..self.code.len() {
            let Inst::Repeat(index) = self.code[at] else { continue };
            let mut seen = vec![];
            let follow = self.first_from(at as u32 + 1, &mut seen);
            let repeat = &mut self.repeats[index as usize];
            let own = match &repeat.what {
                What::Set(set) => First::of_set(set),
                What::Char(c) => First::of_char(*c),
                What::Line => First { ascii: !(1 << 10), wide: true, empty: false },
                What::All => First { ascii: !0, wide: true, empty: false },
            };
            let apart = !follow.empty && follow.ascii & own.ascii == 0 && !(follow.wide && own.wide);
            repeat.longest = apart || matches!(self.code[at + 1], Inst::Match);
            repeat.follow = follow;
        }
    }

    fn first_from(&self, mut at: u32, seen: &mut Vec<u32>) -> First {
        loop {
            if seen.contains(&at) {
                return First::NONE; // a loop without progress adds nothing
            }
            if seen.len() > 40 {
                return First::EMPTY;
            }
            seen.push(at);
            match &self.code[at as usize] {
                Inst::Char(c) => return First::of_char(*c),
                Inst::Str(s) => return First::of_char(s[0]),
                Inst::Set(set) => return First::of_set(&self.sets[*set as usize]),
                Inst::Any => return First { ascii: !0, wide: true, empty: false },
                Inst::AnyLine => return First { ascii: !(1 << 10), wide: true, empty: false },
                Inst::Repeat(index) => {
                    let repeat = &self.repeats[*index as usize];
                    let own = match &repeat.what {
                        What::Set(set) => First::of_set(set),
                        What::Char(c) => First::of_char(*c),
                        What::Line => First { ascii: !(1 << 10), wide: true, empty: false },
                        What::All => First { ascii: !0, wide: true, empty: false },
                    };
                    return if repeat.min > 0 { own } else { own.or(self.first_from(at + 1, seen)) };
                }
                Inst::Jump(to) => at = *to,
                Inst::Split(a, b) => return self.first_from(*a, seen).or(self.first_from(*b, seen)),
                Inst::Enter(_, to) | Inst::Moved(_, to) => {
                    return self.first_from(at + 1, seen).or(self.first_from(*to, seen));
                }
                Inst::Switch(targets) => {
                    let mut all = First::NONE;
                    let mut last = NONE;
                    for (class, &target) in targets.iter().enumerate() {
                        if matches!(self.code[target as usize], Inst::Fail) {
                            continue;
                        }
                        match class {
                            0..128 => all.ascii |= 1 << class,
                            128 => all.wide = true,
                            _ => last = target,
                        }
                    }
                    if last != NONE {
                        return First::EMPTY;
                    }
                    return all;
                }
                Inst::Save(_) | Inst::Clear(_) | Inst::At(_) => at += 1,
                Inst::Look(_, _, after) => at = *after,
                Inst::BackRef(..) | Inst::Cond(..) | Inst::Match => return First::EMPTY,
                Inst::Fail => return First::NONE,
            }
        }
    }
}

enum Frame {
    /// Go on at this instruction and position.
    Go(u32, u32),
    Slot(u32, u32),
    Register(u32, u32),
    /// (instruction, least position, current position)
    Shorter(u32, u32, u32),
    Longer(u32, u32, u32),
}

/// Memory reused between matches.
#[derive(Default)]
pub struct Scratch {
    stack: Vec<Frame>,
    /// Start and end of each group, `u32::MAX` if it did not match.
    pub slots: Vec<u32>,
    registers: Vec<u32>,
    steps: u32,
}

impl Scratch {
    pub fn group(&self, number: usize) -> Option<(usize, usize)> {
        let (from, to) = (self.slots[2 * number], self.slots[2 * number + 1]);
        (from != NONE && to != NONE).then_some((from as usize, to as usize))
    }
}

impl What {
    #[inline(always)]
    fn has(&self, c: u32) -> bool {
        match self {
            What::Set(set) => set.has(c),
            What::Char(own) => *own == c,
            What::Line => c != 10,
            What::All => true,
        }
    }

    /// The end of the run that starts at `at` and is at most `end`.
    #[inline(always)]
    fn run<T: Text>(&self, text: T, mut at: usize, end: usize) -> usize {
        match self {
            What::All => return end,
            What::Set(set) => {
                while at < end && set.has(text.at(at)) {
                    at += 1;
                }
            }
            What::Char(own) => {
                while at < end && text.at(at) == *own {
                    at += 1;
                }
            }
            What::Line => {
                while at < end && text.at(at) != 10 {
                    at += 1;
                }
            }
        }
        at
    }
}

fn at_holds<T: Text>(at: At, text: T, pos: usize, end: usize) -> bool {
    match at {
        At::Start => pos == 0,
        At::LineStart => pos == 0 || text.at(pos - 1) == 10,
        At::End => pos == end || pos + 1 == end && text.at(pos) == 10,
        At::LineEnd => pos == end || text.at(pos) == 10,
        At::VeryEnd => pos == end,
        At::Boundary | At::NonBoundary => {
            if end == 0 {
                return at == At::NonBoundary && unicode::empty_non_boundary();
            }
            let before = pos > 0 && unicode::is_word(text.at(pos - 1));
            let after = pos < end && unicode::is_word(text.at(pos));
            (before != after) == (at == At::Boundary)
        }
    }
}

impl Program {
    /// Matches at `pos`, as `pattern.match(text, pos, end)`. Returns the end.
    #[inline]
    pub fn run<T: Text>(
        &self,
        py: Python<'_>,
        text: T,
        pos: usize,
        end: usize,
        scratch: &mut Scratch,
    ) -> PyResult<Option<usize>> {
        scratch.stack.clear();
        scratch.slots.clear();
        scratch.slots.resize(self.slots, NONE);
        scratch.registers.clear();
        scratch.registers.resize(self.registers, NONE);
        self.go(py, text, 0, pos, end, scratch)
    }

    fn go<T: Text>(
        &self,
        py: Python<'_>,
        text: T,
        start: u32,
        mut pos: usize,
        end: usize,
        s: &mut Scratch,
    ) -> PyResult<Option<usize>> {
        let base = s.stack.len();
        let mut pc = start as usize;
        loop {
            let going = 'step: {
                match &self.code[pc] {
                    Inst::Char(c) => {
                        if pos >= end || text.at(pos) != *c {
                            break 'step false;
                        }
                        pos += 1;
                    }
                    Inst::Str(string) => {
                        if end - pos < string.len() || !string.iter().zip(pos..).all(|(c, i)| text.at(i) == *c) {
                            break 'step false;
                        }
                        pos += string.len();
                    }
                    Inst::Set(set) => {
                        if pos >= end || !self.sets[*set as usize].has(text.at(pos)) {
                            break 'step false;
                        }
                        pos += 1;
                    }
                    Inst::Any => {
                        if pos >= end {
                            break 'step false;
                        }
                        pos += 1;
                    }
                    Inst::AnyLine => {
                        if pos >= end || text.at(pos) == 10 {
                            break 'step false;
                        }
                        pos += 1;
                    }
                    Inst::Jump(to) => {
                        pc = *to as usize;
                        break 'step true;
                    }
                    Inst::Split(a, b) => {
                        s.stack.push(Frame::Go(*b, pos as u32));
                        pc = *a as usize;
                        break 'step true;
                    }
                    Inst::Enter(first, to) => {
                        if !self.firsts[*first as usize].allows(text, pos, end) {
                            pc = *to as usize;
                            break 'step true;
                        }
                        s.stack.push(Frame::Go(*to, pos as u32));
                    }
                    Inst::Switch(targets) => {
                        pc = targets[class_at(text, pos, end)] as usize;
                        break 'step true;
                    }
                    Inst::Repeat(index) => {
                        let repeat = &self.repeats[*index as usize];
                        let least = pos + repeat.min as usize;
                        if repeat.greedy {
                            let most = if repeat.max == MANY { end } else { end.min(pos + repeat.max as usize) };
                            pos = repeat.what.run(text, pos, most);
                            if pos < least {
                                break 'step false;
                            }
                            if !repeat.longest {
                                while !repeat.follow.allows(text, pos, end) {
                                    if pos == least {
                                        break 'step false;
                                    }
                                    pos -= 1;
                                }
                                if pos > least {
                                    s.stack.push(Frame::Shorter(pc as u32, least as u32, pos as u32));
                                }
                            }
                        } else {
                            if least > end || repeat.what.run(text, pos, least) < least {
                                break 'step false;
                            }
                            s.stack.push(Frame::Longer(pc as u32, pos as u32, least as u32));
                            pos = least;
                        }
                    }
                    Inst::Save(slot) => {
                        let old = std::mem::replace(&mut s.slots[*slot as usize], pos as u32);
                        s.stack.push(Frame::Slot(*slot, old));
                    }
                    Inst::Clear(register) => {
                        let old = std::mem::replace(&mut s.registers[*register as usize], NONE);
                        s.stack.push(Frame::Register(*register, old));
                    }
                    Inst::Moved(register, to) => {
                        let old = s.registers[*register as usize];
                        if old == pos as u32 {
                            pc = *to as usize;
                            break 'step true;
                        }
                        s.registers[*register as usize] = pos as u32;
                        s.stack.push(Frame::Register(*register, old));
                    }
                    Inst::At(at) => {
                        if !at_holds(*at, text, pos, end) {
                            break 'step false;
                        }
                    }
                    Inst::Look(negate, back, after) => {
                        let mark = s.stack.len();
                        let found = if pos < *back as usize {
                            false
                        } else {
                            self.go(py, text, pc as u32 + 1, pos - *back as usize, end, s)?.is_some()
                        };
                        if found && *negate {
                            while s.stack.len() > mark {
                                s.undo();
                            }
                        } else if found {
                            // Its groups stay, its other choices do not.
                            let mut keep = mark;
                            for i in mark..s.stack.len() {
                                if matches!(s.stack[i], Frame::Slot(..) | Frame::Register(..)) {
                                    s.stack.swap(keep, i);
                                    keep += 1;
                                }
                            }
                            s.stack.truncate(keep);
                        }
                        if found == *negate {
                            break 'step false;
                        }
                        pc = *after as usize;
                        break 'step true;
                    }
                    Inst::BackRef(group, ignore_case) => {
                        let Some((from, to)) = s.group(*group as usize).filter(|(from, to)| from <= to) else {
                            break 'step false;
                        };
                        if end - pos < to - from {
                            break 'step false;
                        }
                        let same = (from..to).zip(pos..).all(|(i, j)| {
                            let (a, b) = (text.at(i), text.at(j));
                            a == b || *ignore_case && unicode::lower(a) == unicode::lower(b)
                        });
                        if !same {
                            break 'step false;
                        }
                        pos += to - from;
                    }
                    Inst::Cond(group, no) => {
                        if s.group(*group as usize).is_none() {
                            pc = *no as usize;
                            break 'step true;
                        }
                    }
                    Inst::Match => return Ok(Some(pos)),
                    Inst::Fail => break 'step false,
                }
                pc += 1;
                true
            };
            if going {
                continue;
            }
            // Back to the last choice.
            s.steps = s.steps.wrapping_add(1);
            if s.steps & 0xfffff == 0 {
                py.check_signals()?;
            }
            loop {
                if s.stack.len() == base {
                    return Ok(None);
                }
                match s.stack.last_mut().unwrap() {
                    Frame::Go(to, at) => {
                        (pc, pos) = (*to as usize, *at as usize);
                        s.stack.pop();
                        break;
                    }
                    Frame::Slot(..) | Frame::Register(..) => s.undo(),
                    Frame::Shorter(at, least, current) => {
                        let repeat_at = *at as usize;
                        let Inst::Repeat(index) = self.code[repeat_at] else { unreachable!() };
                        let follow = &self.repeats[index as usize].follow;
                        let least = *least as usize;
                        let mut to = *current as usize - 1;
                        while to > least && !follow.allows(text, to, end) {
                            to -= 1;
                        }
                        *current = to as u32;
                        if to == least {
                            s.stack.pop();
                            if !follow.allows(text, to, end) {
                                continue;
                            }
                        }
                        (pc, pos) = (repeat_at + 1, to);
                        break;
                    }
                    Frame::Longer(at, from, current) => {
                        let repeat_at = *at as usize;
                        let Inst::Repeat(index) = self.code[repeat_at] else { unreachable!() };
                        let repeat = &self.repeats[index as usize];
                        let most = if repeat.max == MANY { end } else { end.min(*from as usize + repeat.max as usize) };
                        let mut to = *current as usize;
                        let found = loop {
                            if to >= most || !repeat.what.has(text.at(to)) {
                                break false;
                            }
                            to += 1;
                            if repeat.follow.allows(text, to, end) {
                                break true;
                            }
                        };
                        if !found {
                            s.stack.pop();
                            continue;
                        }
                        *current = to as u32;
                        (pc, pos) = (repeat_at + 1, to);
                        break;
                    }
                }
            }
        }
    }
}

impl Scratch {
    fn undo(&mut self) {
        match self.stack.pop() {
            Some(Frame::Slot(slot, old)) => self.slots[slot as usize] = old,
            Some(Frame::Register(register, old)) => self.registers[register as usize] = old,
            _ => {}
        }
    }
}
