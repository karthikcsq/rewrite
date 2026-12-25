//! LZW, RunLength, ASCII85 and RC4.

pub enum Lzw {
    Done {
        output: Vec<u8>,
        ignored: u64,
    },
    /// The output is longer than the limit.
    OverLimit {
        length: usize,
        ignored: u64,
    },
    /// Invalid data: pypdf's own code decides what to do.
    Unsupported,
}

const CLEAR: usize = 256;
const END: usize = 257;
const FIRST: usize = 258;
const TABLE: usize = 4096;

/// Every table string is a piece of the output already written, so the table
/// holds (start, length) and no strings are built.
pub fn lzw(data: &[u8], early: usize, limit: usize) -> Lzw {
    let mut table = [(0usize, 0usize); TABLE];
    let mut out = vec![0u8; data.len().saturating_mul(6).min(limit) + 8192];
    let mut at = 0; // output length
    let mut ignored = 0;
    let bits = data.len() * 8;
    let mut bit = 0;
    let mut width = 9;
    let mut next = FIRST;
    let mut previous = (0, 0); // length 0: none
    while bit + width <= bits {
        let word = match data[bit / 8..] {
            [a, b, c, d, ..] => u32::from_be_bytes([a, b, c, d]),
            ref tail => {
                let mut bytes = [0; 4];
                bytes[..tail.len()].copy_from_slice(tail);
                u32::from_be_bytes(bytes)
            }
        };
        let code = ((word << (bit % 8)) >> (32 - width)) as usize;
        bit += width;

        // No string is longer than the table, so this leaves room for one.
        if out.len() - at < 2 * TABLE {
            out.resize(out.len() * 2, 0);
        }
        let length;
        if code < CLEAR {
            out[at] = code as u8;
            length = 1;
        } else if code == CLEAR {
            (width, next, previous) = (9, FIRST, (0, 0));
            continue;
        } else if code == END {
            break;
        } else {
            let start;
            if code < next {
                (start, length) = table[code];
            } else if code == next && previous.1 > 0 {
                // The string being defined now: the previous one and its first byte.
                (start, length) = (previous.0, previous.1 + 1);
            } else {
                return Lzw::Unsupported;
            }
            // 16 bytes at a time. The excess is overwritten by the next string.
            // The string may end with the first byte written here, so go forward.
            let mut done = 0;
            while done < length {
                let piece: [u8; 16] = *out[start + done..].first_chunk().unwrap();
                *out[at + done..].first_chunk_mut().unwrap() = piece;
                done += 16;
            }
            if code == next {
                out[at + length - 1] = out[at];
            }
        }
        if previous.1 > 0 {
            if next < TABLE {
                table[next] = (previous.0, previous.1 + 1);
                next += 1;
                if matches!(next + early, 512 | 1024 | 2048) {
                    width += 1;
                }
            } else {
                ignored += 1;
            }
        }
        previous = (at, length);
        at += length;
        if at > limit {
            return Lzw::OverLimit { length: at, ignored };
        }
    }
    out.truncate(at);
    Lzw::Done { output: out, ignored }
}

#[derive(Clone, Copy, PartialEq)]
pub enum RunEnd {
    Marker = 0,
    /// The data ended where a length byte was expected.
    NoMarker = 1,
    /// The data ended after a length byte that needs a value.
    NoValue = 2,
    OverLimit = 3,
}

/// Returns the output, the input bytes used and how it ended.
pub fn run_length(data: &[u8], limit: usize) -> (Vec<u8>, usize, RunEnd) {
    let mut out = Vec::with_capacity(data.len().saturating_mul(4).min(limit));
    let mut at = 0;
    // A literal run cut short by the end counts in full towards the limit.
    let mut declared = 0;
    loop {
        let Some(&length) = data.get(at) else { return (out, at, RunEnd::NoMarker) };
        at += 1;
        match length {
            128 => return (out, at, RunEnd::Marker),
            0..128 => {
                let count = length as usize + 1;
                let end = (at + count).min(data.len());
                out.extend_from_slice(&data[at..end]);
                at = end;
                declared += count;
            }
            129.. => {
                let Some(&value) = data.get(at) else { return (out, at, RunEnd::NoValue) };
                at += 1;
                let count = 257 - length as usize;
                out.resize(out.len() + count, value);
                declared += count;
            }
        }
        if declared > limit {
            return (out, at, RunEnd::OverLimit);
        }
    }
}

/// Five digits to four bytes. None if a digit or the value is out of range.
#[inline(always)]
fn ascii85_group(group: &[u8; 5]) -> Option<[u8; 4]> {
    let mut value = 0u64;
    let mut valid = true;
    for &c in group {
        let digit = c.wrapping_sub(b'!');
        valid &= digit < 85;
        value = value * 85 + digit as u64;
    }
    if !valid {
        return None;
    }
    u32::try_from(value).ok().map(u32::to_be_bytes)
}

/// `data` without whitespace and markers. None if anything is invalid.
pub fn ascii85(mut data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() / 5 * 4 + 8);
    loop {
        if let [b'z', rest @ ..] = data {
            out.extend_from_slice(&[0; 4]);
            data = rest;
        } else if let Some((group, rest)) = data.split_first_chunk() {
            out.extend_from_slice(&ascii85_group(group)?);
            data = rest;
        } else {
            break;
        }
    }
    if !data.is_empty() {
        // k characters give k - 1 bytes
        let mut group = [b'u'; 5];
        group[..data.len()].copy_from_slice(data);
        out.extend_from_slice(&ascii85_group(&group)?[..data.len() - 1]);
    }
    Some(out)
}

/// `key` must not be empty.
pub fn rc4_state(key: &[u8]) -> [u8; 256] {
    let mut state: [u8; 256] = core::array::from_fn(|i| i as u8);
    let mut j = 0u8;
    for (i, k) in (0..256).zip(key.iter().cycle()) {
        j = j.wrapping_add(state[i]).wrapping_add(*k);
        state.swap(i, j as usize);
    }
    state
}

pub fn rc4_xor(state: &[u8; 256], data: &[u8], out: &mut [u8]) {
    let mut state = state.map(u32::from);
    let (mut i, mut j) = (0u8, 0u8);
    for (d, s) in out.iter_mut().zip(data) {
        i = i.wrapping_add(1);
        let x = state[i as usize];
        j = j.wrapping_add(x as u8);
        let y = state[j as usize];
        state[i as usize] = y;
        state[j as usize] = x;
        *d = s ^ state[x.wrapping_add(y) as u8 as usize] as u8;
    }
}
