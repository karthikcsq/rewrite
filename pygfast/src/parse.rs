//! Python's regex syntax. The rules follow CPython's `re/_parser.py`.
//!
//! `None` means "not handled here": a syntax error or a feature that is left to
//! Python's `re`, which then reports the error or runs the pattern.
use crate::unicode;
use std::collections::HashMap;

pub const IGNORECASE: u32 = 2;
pub const MULTILINE: u32 = 8;
pub const DOTALL: u32 = 16;
pub const UNICODE: u32 = 32;
pub const VERBOSE: u32 = 64;

pub const MANY: u32 = u32::MAX;

/// A set of characters. For characters above ASCII the test is: map to
/// lowercase if `lower`, look in `ranges` and `classes`, then apply `negate`.
#[derive(Clone, Debug, PartialEq)]
pub struct Set {
    /// The final answer for each ASCII character.
    pub ascii: u128,
    ranges: Vec<(u32, u32)>,
    /// Ranges past U+FFFF of a set that ignores case. They also hold characters
    /// whose uppercase is in them.
    upper_ranges: Vec<(u32, u32)>,
    /// Properties that put a character in the set, then those whose absence does.
    classes: u8,
    not_classes: u8,
    negate: bool,
    lower: bool,
}

impl Set {
    fn new(ranges: Vec<(u32, u32)>, classes: u8, not_classes: u8, negate: bool, lower: bool) -> Self {
        Self::with_upper(ranges, vec![], classes, not_classes, negate, lower)
    }

    fn with_upper(
        mut ranges: Vec<(u32, u32)>,
        upper_ranges: Vec<(u32, u32)>,
        classes: u8,
        not_classes: u8,
        negate: bool,
        lower: bool,
    ) -> Self {
        ranges.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(ranges.len().min(64));
        for (from, to) in ranges {
            match merged.last_mut() {
                Some(last) if from <= last.1.saturating_add(1) => last.1 = last.1.max(to),
                _ => merged.push((from, to)),
            }
        }
        let mut set = Self { ascii: 0, ranges: merged, upper_ranges, classes, not_classes, negate, lower };
        for c in 0..128u8 {
            let seen = if lower { c.to_ascii_lowercase() } else { c };
            if set.holds(seen as u32, unicode::ascii_flags(seen)) != negate {
                set.ascii |= 1 << c;
            }
        }
        set
    }

    fn holds(&self, c: u32, flags: u8) -> bool {
        let within = |ranges: &[(u32, u32)], c| ranges.iter().any(|&(from, to)| from <= c && c <= to);
        flags & self.classes != 0
            || !flags & self.not_classes != 0
            || within(&self.ranges, c)
            || !self.upper_ranges.is_empty()
                && (within(&self.upper_ranges, c) || within(&self.upper_ranges, unicode::upper(c)))
    }

    #[inline(always)]
    pub fn has(&self, c: u32) -> bool {
        if c < 128 { self.ascii >> c & 1 != 0 } else { self.has_wide(c) }
    }

    #[cold]
    fn has_wide(&self, c: u32) -> bool {
        let c = if self.lower { unicode::lower(c) } else { c };
        let flags = if self.classes | self.not_classes == 0 {
            0
        } else if c < 128 {
            unicode::ascii_flags(c as u8)
        } else {
            unicode::flags(c)
        };
        self.holds(c, flags) != self.negate
    }

    /// Whether it may hold a character above ASCII. Never wrongly false.
    pub fn may_be_wide(&self) -> bool {
        self.negate
            || self.lower
            || !self.upper_ranges.is_empty()
            || self.classes | self.not_classes != 0
            || self.ranges.last().is_some_and(|&(_, to)| to >= 128)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum At {
    Start,
    LineStart,
    /// The end, or before a final newline.
    End,
    LineEnd,
    VeryEnd,
    Boundary,
    NonBoundary,
}

#[derive(Clone, Debug)]
pub enum Node {
    Char(u32),
    Set(Set),
    /// Any character, newline included or not.
    Any(bool),
    Seq(Vec<Node>),
    Alt(Vec<Node>),
    Repeat {
        min: u32,
        max: u32,
        greedy: bool,
        body: Box<Node>,
    },
    /// A capturing group, numbered from 1.
    Group(usize, Box<Node>),
    Look {
        behind: bool,
        negate: bool,
        body: Box<Node>,
    },
    At(At),
    BackRef {
        group: usize,
        ignore_case: bool,
    },
    /// Whether the group matched decides which one applies.
    Cond {
        group: usize,
        yes: Box<Node>,
        no: Box<Node>,
    },
}

pub struct Parsed {
    pub node: Node,
    pub groups: usize,
    /// `re` gives a FutureWarning for this pattern.
    pub warns: bool,
}

pub struct Parser<'a> {
    text: &'a [u32],
    at: usize,
    flags: u32,
    groups: usize,
    open: Vec<usize>,
    names: HashMap<Vec<u32>, usize>,
    warns: bool,
    /// Groups opened from here on are inside a lookbehind.
    lookbehind: Option<usize>,
    depth: usize,
    /// Fetches the properties of a character above ASCII.
    load: &'a mut dyn FnMut(u32) -> Option<()>,
}

enum Escape {
    Char(u32),
    /// (property, negated)
    Class(u8, bool),
    At(At),
    Group(usize),
}

fn is(c: Option<u32>, wanted: char) -> bool {
    c == Some(wanted as u32)
}

fn digit(c: Option<u32>, radix: u32) -> Option<u32> {
    c.filter(|&c| c < 128).and_then(|c| (c as u8 as char).to_digit(radix))
}

pub fn parse(text: &[u32], flags: u32, load: &mut dyn FnMut(u32) -> Option<()>) -> Option<Parsed> {
    if flags & !(IGNORECASE | MULTILINE | DOTALL | UNICODE | VERBOSE) != 0 || flags & UNICODE == 0 {
        return None;
    }
    let mut parser = Parser {
        text,
        at: 0,
        flags,
        groups: 0,
        open: vec![],
        names: HashMap::new(),
        warns: false,
        lookbehind: None,
        depth: 0,
        load,
    };
    let node = parser.alternatives()?;
    if parser.at < text.len() {
        return None; // unbalanced parenthesis
    }
    Some(Parsed { node, groups: parser.groups, warns: parser.warns })
}

impl Parser<'_> {
    fn peek(&self) -> Option<u32> {
        self.text.get(self.at).copied()
    }

    fn get(&mut self) -> Option<u32> {
        let c = self.peek();
        self.at += c.is_some() as usize;
        c
    }

    fn eat(&mut self, wanted: char) -> bool {
        let found = is(self.peek(), wanted);
        self.at += found as usize;
        found
    }

    fn until(&mut self, end: char) -> Option<&[u32]> {
        let from = self.at;
        let length = self.text[from..].iter().position(|&c| c == end as u32)?;
        self.at += length + 1;
        Some(&self.text[from..from + length]).filter(|name| !name.is_empty())
    }

    fn alternatives(&mut self) -> Option<Node> {
        self.depth += 1;
        if self.depth > 200 {
            return None;
        }
        let mut all = vec![self.sequence()?];
        while self.eat('|') {
            all.push(self.sequence()?);
        }
        self.depth -= 1;
        Some(if all.len() == 1 { all.pop().unwrap() } else { Node::Alt(all) })
    }

    fn sequence(&mut self) -> Option<Node> {
        let mut items: Vec<Node> = vec![];
        while let Some(c) = self.peek() {
            if c == '|' as u32 || c == ')' as u32 {
                break;
            }
            self.at += 1;
            let ascii = if c < 128 { c as u8 as char } else { 'a' };
            if self.flags & VERBOSE != 0 {
                if matches!(ascii, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') {
                    continue;
                }
                if ascii == '#' {
                    while self.get().is_some_and(|c| c != '\n' as u32) {}
                    continue;
                }
            }
            match ascii {
                '\\' => {
                    let item = match self.escape()? {
                        Escape::Char(c) => self.literal(c)?,
                        Escape::Class(class, negated) => {
                            let (yes, no) = if negated { (0, class) } else { (class, 0) };
                            Node::Set(Set::new(vec![], yes, no, false, false))
                        }
                        Escape::At(at) => Node::At(at),
                        Escape::Group(group) => Node::BackRef { group, ignore_case: self.flags & IGNORECASE != 0 },
                    };
                    items.push(item);
                }
                '[' => {
                    let set = self.set()?;
                    items.push(Node::Set(set));
                }
                '*' | '+' | '?' | '{' => {
                    let (min, max) = match ascii {
                        '*' => (0, MANY),
                        '+' => (1, MANY),
                        '?' => (0, 1),
                        _ => match self.counts()? {
                            Some(counts) => counts,
                            None => {
                                items.push(Node::Char(c));
                                continue;
                            }
                        },
                    };
                    let greedy = !self.eat('?');
                    if greedy && is(self.peek(), '+') {
                        return None; // possessive
                    }
                    let body = items.pop()?;
                    if matches!(body, Node::At(_) | Node::Repeat { .. }) {
                        return None;
                    }
                    items.push(Node::Repeat { min, max, greedy, body: Box::new(body) });
                }
                '.' => items.push(Node::Any(self.flags & DOTALL != 0)),
                '(' => {
                    let first = items.is_empty() && self.at == 1;
                    if let Some(item) = self.group(first)? {
                        items.push(item);
                    }
                }
                '^' => items.push(Node::At(if self.flags & MULTILINE != 0 { At::LineStart } else { At::Start })),
                '$' => items.push(Node::At(if self.flags & MULTILINE != 0 { At::LineEnd } else { At::End })),
                _ => {
                    let item = self.literal(c)?;
                    items.push(item);
                }
            }
        }
        Some(if items.len() == 1 { items.pop().unwrap() } else { Node::Seq(items) })
    }

    /// After "{". `Some(None)` if it is just a brace.
    fn counts(&mut self) -> Option<Option<(u32, u32)>> {
        let start = self.at;
        if is(self.peek(), '}') {
            return Some(None);
        }
        let low = self.number()?;
        let high = if self.eat(',') { self.number()? } else { low };
        if !self.eat('}') {
            self.at = start;
            return Some(None);
        }
        let (min, max) = (low.unwrap_or(0), high.unwrap_or(MANY));
        if max < min { None } else { Some(Some((min, max))) }
    }

    /// Digits, if any. The outer `None` is for numbers that are too large.
    fn number(&mut self) -> Option<Option<u32>> {
        let mut value = None;
        while let Some(d) = digit(self.peek(), 10) {
            self.at += 1;
            value = Some(value.unwrap_or(0) * 10 + d);
            if value > Some(100_000) {
                return None;
            }
        }
        Some(value)
    }

    /// After "(". `Some(None)` for a comment or flags.
    fn group(&mut self, first: bool) -> Option<Option<Node>> {
        let mut name = None;
        let saved = self.flags;
        if self.eat('?') {
            let c = self.get().filter(|&c| c < 128)? as u8 as char;
            match c {
                'P' if self.eat('<') => name = Some(self.until('>')?.to_vec()),
                'P' if self.eat('=') => {
                    let name = self.until(')')?.to_vec();
                    let group = *self.names.get(&name)?;
                    self.check(group)?;
                    return Some(Some(Node::BackRef { group, ignore_case: self.flags & IGNORECASE != 0 }));
                }
                ':' => {
                    let node = self.alternatives()?;
                    return self.eat(')').then_some(Some(Node::Seq(vec![node])));
                }
                '#' => {
                    while self.get()? != ')' as u32 {}
                    return Some(None);
                }
                '=' | '!' | '<' => {
                    let behind = c == '<';
                    let negate = if behind {
                        match self.get()? {
                            c if c == '=' as u32 => false,
                            c if c == '!' as u32 => true,
                            _ => return None,
                        }
                    } else {
                        c == '!'
                    };
                    let outer = self.lookbehind;
                    if behind && outer.is_none() {
                        self.lookbehind = Some(self.groups);
                    }
                    let body = Box::new(self.alternatives()?);
                    self.lookbehind = outer;
                    return self.eat(')').then_some(Some(Node::Look { behind, negate, body }));
                }
                '(' => {
                    let text = self.until(')')?.to_vec();
                    let group = match self.names.get(&text) {
                        Some(&group) => group,
                        None => {
                            let mut value = 0;
                            for c in text {
                                value = value * 10 + digit(Some(c), 10)? as usize;
                                if value > self.groups {
                                    return None;
                                }
                            }
                            value
                        }
                    };
                    self.check(group)?;
                    let yes = Box::new(self.sequence()?);
                    let no = Box::new(if self.eat('|') { self.sequence()? } else { Node::Seq(vec![]) });
                    return self.eat(')').then_some(Some(Node::Cond { group, yes, no }));
                }
                'i' | 'm' | 's' | 'x' | 'u' | '-' => {
                    self.at -= 1;
                    let mut on = true;
                    loop {
                        let c = self.get().filter(|&c| c < 128)? as u8 as char;
                        let flag = match c {
                            'i' => IGNORECASE,
                            'm' => MULTILINE,
                            's' => DOTALL,
                            'x' => VERBOSE,
                            'u' if on => UNICODE,
                            '-' if on && !is(self.peek(), ':') => {
                                on = false;
                                continue;
                            }
                            ':' => break,
                            ')' if first && on => return Some(None), // for the whole pattern
                            _ => return None,
                        };
                        if on {
                            self.flags |= flag;
                        } else {
                            self.flags &= !flag;
                        }
                    }
                    let node = self.alternatives()?;
                    self.flags = saved;
                    return self.eat(')').then_some(Some(Node::Seq(vec![node])));
                }
                _ => return None,
            }
        }
        self.groups += 1;
        let number = self.groups;
        if let Some(name) = name {
            let plain = |c: &u32| *c < 128 && ((*c as u8).is_ascii_alphanumeric() || *c == '_' as u32);
            if !name.iter().all(plain) || digit(Some(name[0]), 10).is_some() {
                return None;
            }
            if self.names.insert(name, number).is_some() {
                return None;
            }
        }
        self.open.push(number);
        let node = self.alternatives()?;
        self.open.pop();
        self.eat(')').then_some(Some(Node::Group(number, Box::new(node))))
    }

    /// A group can be referred to once it is closed.
    fn check(&self, group: usize) -> Option<()> {
        let known = group >= 1 && group <= self.groups && !self.open.contains(&group);
        (known && self.lookbehind.is_none_or(|from| group <= from)).then_some(())
    }

    fn hex(&mut self, digits: u32) -> Option<u32> {
        let mut value = 0;
        for _ in 0..digits {
            value = value << 4 | digit(self.get(), 16)?;
        }
        (value < 0x110000).then_some(value)
    }

    /// The escapes that mean the same in and out of a set.
    fn common_escape(&mut self, c: u32) -> Option<Escape> {
        let c = if c < 128 { c as u8 as char } else { return Some(Escape::Char(c)) };
        Some(match c {
            'd' => Escape::Class(unicode::DIGIT, false),
            'D' => Escape::Class(unicode::DIGIT, true),
            's' => Escape::Class(unicode::SPACE, false),
            'S' => Escape::Class(unicode::SPACE, true),
            'w' => Escape::Class(unicode::WORD, false),
            'W' => Escape::Class(unicode::WORD, true),
            'a' => Escape::Char(7),
            'f' => Escape::Char(12),
            'n' => Escape::Char(10),
            'r' => Escape::Char(13),
            't' => Escape::Char(9),
            'v' => Escape::Char(11),
            'x' => Escape::Char(self.hex(2)?),
            'u' => Escape::Char(self.hex(4)?),
            'U' => Escape::Char(self.hex(8)?),
            _ if c.is_ascii_alphanumeric() => return None,
            _ => Escape::Char(c as u32),
        })
    }

    fn escape(&mut self) -> Option<Escape> {
        let c = self.get()?;
        let first = digit(Some(c), 10);
        Some(match (if c < 128 { c as u8 as char } else { 'é' }, first) {
            ('A', _) => Escape::At(At::Start),
            ('Z', _) => Escape::At(At::VeryEnd),
            ('b', _) => Escape::At(At::Boundary),
            ('B', _) => Escape::At(At::NonBoundary),
            ('0', _) => {
                let mut value = 0;
                for _ in 0..2 {
                    if let Some(d) = digit(self.peek(), 8) {
                        value = value * 8 + d;
                        self.at += 1;
                    }
                }
                Escape::Char(value)
            }
            (_, Some(first)) => {
                let mut group = first as usize;
                if let Some(second) = digit(self.peek(), 10) {
                    self.at += 1;
                    if let Some(third) = digit(self.peek(), 8).filter(|_| first < 8 && second < 8) {
                        self.at += 1;
                        let value = first * 64 + second * 8 + third;
                        return (value <= 0o377).then_some(Escape::Char(value));
                    }
                    group = group * 10 + second as usize;
                }
                self.check(group)?;
                Escape::Group(group)
            }
            _ => self.common_escape(c)?,
        })
    }

    fn set_escape(&mut self) -> Option<Escape> {
        let c = self.get()?;
        if c == 'b' as u32 {
            return Some(Escape::Char(8));
        }
        if let Some(mut value) = digit(Some(c), 8) {
            for _ in 0..2 {
                if let Some(d) = digit(self.peek(), 8) {
                    value = value * 8 + d;
                    self.at += 1;
                }
            }
            return (value <= 0o377).then_some(Escape::Char(value));
        }
        self.common_escape(c)
    }

    /// After "[".
    fn set(&mut self) -> Option<Set> {
        let negate = self.eat('^');
        let start = self.at;
        if is(self.peek(), '[') {
            self.warns = true;
        }
        let (mut ranges, mut classes, mut not_classes) = (vec![], 0, 0);
        loop {
            let from = self.at;
            let c = self.get()?;
            if c == ']' as u32 && from != start {
                break;
            }
            let item = if c == '\\' as u32 {
                self.set_escape()?
            } else {
                if from != start && c < 128 && matches!(c as u8, b'-' | b'&' | b'~' | b'|') && self.peek() == Some(c) {
                    self.warns = true;
                }
                Escape::Char(c)
            };
            if self.eat('-') {
                let end = self.get()?;
                if end == ']' as u32 {
                    ranges.push(('-' as u32, '-' as u32));
                    self.at -= 1; // handled as the end after this item
                } else {
                    let end = if end == '\\' as u32 {
                        self.set_escape()?
                    } else {
                        if end == '-' as u32 {
                            self.warns = true;
                        }
                        Escape::Char(end)
                    };
                    let (Escape::Char(low), Escape::Char(high)) = (item, end) else { return None };
                    if high < low {
                        return None;
                    }
                    ranges.push((low, high));
                    continue;
                }
            }
            match item {
                Escape::Char(c) => ranges.push((c, c)),
                Escape::Class(class, false) => classes |= class,
                Escape::Class(class, true) => not_classes |= class,
                _ => return None,
            }
        }
        self.fold(ranges, classes, not_classes, negate)
    }

    fn literal(&mut self, c: u32) -> Option<Node> {
        if self.flags & IGNORECASE == 0 {
            return Some(Node::Char(c));
        }
        if c > 0xffff {
            (self.load)(c)?;
            if !unicode::is_cased(c) {
                return Some(Node::Char(c));
            }
            return Some(Node::Set(Set::new(vec![(unicode::lower(c), unicode::lower(c))], 0, 0, false, true)));
        }
        let set = self.fold(vec![(c, c)], 0, 0, false)?;
        Some(if set.lower { Node::Set(set) } else { Node::Char(c) })
    }

    /// Without regard to case, `re` compares the lowercase of the text with the
    /// lowercase of the set, plus a few characters that share an uppercase.
    fn fold(&mut self, ranges: Vec<(u32, u32)>, classes: u8, not_classes: u8, negate: bool) -> Option<Set> {
        if self.flags & IGNORECASE == 0 {
            return Some(Set::new(ranges, classes, not_classes, negate, false));
        }
        let mut cased = false;
        let mut folded: Vec<(u32, u32)> = vec![];
        let mut upper_ranges = vec![];
        for &(from, to) in &ranges {
            if to > 0xffff {
                // `re` does not fold these. It looks up both cases instead.
                cased = true;
                if from == to {
                    folded.push((from, to));
                    continue;
                }
                upper_ranges.push((from, to));
            }
            for c in from..=to.min(0xffff) {
                if c >= 128 {
                    (self.load)(c)?;
                }
                let lower = unicode::lower(c);
                cased |= unicode::is_cased(c);
                match folded.last_mut() {
                    Some(last) if last.1 + 1 == lower => last.1 = lower,
                    Some(last) if last.0 <= lower && lower <= last.1 => {}
                    _ => folded.push((lower, lower)),
                }
                folded.extend(unicode::fixes(lower).iter().map(|&c| (c, c)));
            }
        }
        let ranges = if cased { folded } else { ranges };
        Some(Set::with_upper(ranges, upper_ranges, classes, not_classes, negate, cased))
    }
}
