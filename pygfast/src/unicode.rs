//! Character properties, asked from the running Python so they always match its
//! Unicode version. They are fetched 256 characters at a time and kept.
use pyo3::prelude::*;
use pyo3::types::PyBytes;
use std::sync::OnceLock;

pub const WORD: u8 = 1;
pub const DIGIT: u8 = 2;
pub const SPACE: u8 = 4;
pub const CASED: u8 = 8;

struct Page {
    flags: [u8; 256],
    lower: [u32; 256],
    upper: [u32; 256],
}

static PAGES: [OnceLock<Box<Page>>; 0x1100] = [const { OnceLock::new() }; 0x1100];
static HELPERS: OnceLock<Py<PyAny>> = OnceLock::new();
/// Lowercase characters with other characters that count as equal, from `re`.
static FIXES: OnceLock<Vec<(u32, Vec<u32>)>> = OnceLock::new();
/// Python 3.14 lets \B match an empty string.
static EMPTY_NON_BOUNDARY: OnceLock<bool> = OnceLock::new();

/// `page(n)` returns 256 flag bytes, 256 lowercase and 256 uppercase code points.
pub fn setup(page: Py<PyAny>, fixes: Vec<(u32, Vec<u32>)>, empty_non_boundary: bool) {
    let _ = HELPERS.set(page);
    let _ = FIXES.set(fixes);
    let _ = EMPTY_NON_BOUNDARY.set(empty_non_boundary);
}

pub fn empty_non_boundary() -> bool {
    *EMPTY_NON_BOUNDARY.get().unwrap_or(&false)
}

pub fn fixes(c: u32) -> &'static [u32] {
    let all = FIXES.get().map(Vec::as_slice).unwrap_or(&[]);
    all.iter().find(|(from, _)| *from == c).map(|(_, to)| to.as_slice()).unwrap_or(&[])
}

/// Must be called for a character before asking for its properties.
pub fn load(py: Python<'_>, c: u32) -> PyResult<()> {
    let number = (c >> 8) as usize;
    if PAGES[number].get().is_some() {
        return Ok(());
    }
    let helper = HELPERS.get().expect("setup() was not called");
    let (flags, lower, upper): (Bound<'_, PyBytes>, Vec<u32>, Vec<u32>) =
        helper.bind(py).call1((number,))?.extract()?;
    let page = Page {
        flags: flags.as_bytes().try_into()?,
        lower: lower.try_into().unwrap(),
        upper: upper.try_into().unwrap(),
    };
    let _ = PAGES[number].set(Box::new(page));
    Ok(())
}

#[inline]
fn page(c: u32) -> &'static Page {
    PAGES[(c >> 8) as usize].get().expect("character page not loaded")
}

#[inline]
pub fn flags(c: u32) -> u8 {
    page(c).flags[(c & 255) as usize]
}

#[inline]
pub fn lower(c: u32) -> u32 {
    if c < 128 { (c as u8).to_ascii_lowercase() as u32 } else { page(c).lower[(c & 255) as usize] }
}

pub fn upper(c: u32) -> u32 {
    if c < 128 { (c as u8).to_ascii_uppercase() as u32 } else { page(c).upper[(c & 255) as usize] }
}

#[inline]
pub fn is_word(c: u32) -> bool {
    if c < 128 { (c as u8).is_ascii_alphanumeric() || c == '_' as u32 } else { flags(c) & WORD != 0 }
}

pub fn is_cased(c: u32) -> bool {
    if c < 128 { (c as u8).is_ascii_alphabetic() } else { flags(c) & CASED != 0 }
}

/// The flags of an ASCII character.
pub fn ascii_flags(c: u8) -> u8 {
    let mut flags = 0;
    if c.is_ascii_alphanumeric() || c == b'_' {
        flags |= WORD;
    }
    if c.is_ascii_digit() {
        flags |= DIGIT;
    }
    if matches!(c, 9..=13 | 28..=32) {
        flags |= SPACE;
    }
    flags
}
