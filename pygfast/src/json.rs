//! `JsonLexer`, which is a state machine and not a regex lexer.
//!
//! It accepts anything: a number is any run of number characters, a constant
//! any run of the letters in "true", "false" and "null".
use crate::program::Text;

pub const ERROR: u32 = 0;
pub const SPACE: u32 = 1;
pub const STRING: u32 = 2;
pub const TAG: u32 = 3;
pub const CONSTANT: u32 = 4;
pub const INTEGER: u32 = 5;
pub const FLOAT: u32 = 6;
pub const PUNCTUATION: u32 = 7;
pub const LINE_COMMENT: u32 = 8;
pub const COMMENT: u32 = 9;

fn one_of(c: u32, set: &[u8]) -> bool {
    c < 128 && set.contains(&(c as u8))
}

/// (token, start, end) for the whole text.
pub fn tokens<T: Text>(text: T, n: usize) -> Vec<(u32, u32, u32)> {
    let mut out: Vec<(u32, u32, u32)> = Vec::with_capacity(n / 6);
    // Where strings may still turn out to be keys. After a string, spaces and
    // comments leave that open. A colon makes the strings keys.
    let mut open = 0;
    let mut at = 0;
    let run = |mut at: usize, set: &[u8]| {
        while at < n && one_of(text.at(at), set) {
            at += 1;
        }
        at
    };
    while at < n {
        let start = at;
        let c = text.at(at);
        let mut keep_open = false;
        let token = match if c < 128 { c as u8 } else { 0 } {
            b'"' => {
                at += 1;
                let mut closed = false;
                while at < n {
                    let c = text.at(at);
                    at += 1;
                    if c == '"' as u32 {
                        closed = true;
                        break;
                    }
                    if c == '\\' as u32 && at < n {
                        let escaped = text.at(at);
                        at += 1;
                        if escaped == 'u' as u32 {
                            // Up to four digits. The character after fewer is skipped.
                            for _ in 0..4 {
                                if at >= n {
                                    break;
                                }
                                at += 1;
                                if !one_of(text.at(at - 1), b"0123456789abcdefABCDEF") {
                                    break;
                                }
                            }
                        }
                    }
                }
                keep_open = true;
                if closed { STRING } else { ERROR }
            }
            b' ' | b'\n' | b'\r' | b'\t' => {
                at = run(at, b" \n\r\t");
                keep_open = true;
                SPACE
            }
            b'f' | b'n' | b't' => {
                at = run(at, b"truefalsn");
                CONSTANT
            }
            b'-' | b'0'..=b'9' => {
                at = run(at, b"-0123456789.eE+");
                if (start..at).any(|i| one_of(text.at(i), b".eE+")) { FLOAT } else { INTEGER }
            }
            b':' | b'{' | b'}' | b'[' | b']' | b',' => {
                if c == ':' as u32 {
                    out[open..].iter_mut().filter(|item| item.0 == STRING).for_each(|item| item.0 = TAG);
                }
                at = run(at + 1, b"{}[],");
                PUNCTUATION
            }
            b'/' if at + 1 < n && text.at(at + 1) == '/' as u32 => {
                while at < n && text.at(at) != '\n' as u32 {
                    at += 1;
                }
                keep_open = true;
                LINE_COMMENT
            }
            b'/' if at + 1 < n && text.at(at + 1) == '*' as u32 => {
                at += 2;
                let mut star = false;
                let mut closed = false;
                while at < n && !closed {
                    let c = text.at(at);
                    at += 1;
                    // A second star leaves the first one waiting.
                    closed = star && c == '/' as u32;
                    star = c == '*' as u32;
                }
                keep_open = true;
                if closed { COMMENT } else { ERROR }
            }
            _ => {
                at += 1;
                ERROR
            }
        };
        out.push((token, start as u32, at as u32));
        if !keep_open {
            open = out.len();
        }
    }
    out
}
