//! Unpacks one ordinary gzip stream on many threads.
//!
//! Gzip refers back up to 32 KiB, so a thread that starts in the middle does
//! not know what those references mean. It looks for the start of a block,
//! writes a marker for each byte it cannot know, and the markers are replaced
//! once the piece before is done. This is the method of pugz and rapidgzip.
//!
//! A start is a guess. It counts only if the piece before ends on exactly that
//! bit, otherwise the piece is decoded again from the right place. The gzip
//! checksums are verified at the end.
use crate::ordered;
use std::io::{Error, ErrorKind, Result};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

const WINDOW: usize = 32768;
const MARK: u16 = 0x8000;
/// Compressed bytes per piece.
pub const PIECE: usize = 256 << 10;

fn bad(why: &str) -> Error {
    Error::new(ErrorKind::InvalidData, format!("gzip: {why}"))
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    buf: u64,
    have: u32,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8], bit: u64) -> Self {
        let mut b = Bits { data, at: (bit / 8) as usize, buf: 0, have: 0 };
        b.fill();
        b.drop((bit % 8) as u32);
        b
    }

    /// Leaves at least 56 bits, zeros after the end of the data.
    #[inline(always)]
    fn fill(&mut self) {
        if let Some(w) = self.data.get(self.at..self.at + 8) {
            self.buf |= u64::from_le_bytes(w.try_into().unwrap()) << self.have;
            let n = (63 - self.have) / 8;
            self.at += n as usize;
            self.have += n * 8;
        } else {
            while self.have < 56 {
                let b = self.data.get(self.at).copied().unwrap_or(0);
                self.buf |= u64::from(b) << self.have;
                self.at += 1;
                self.have += 8;
            }
        }
    }

    #[inline(always)]
    fn drop(&mut self, n: u32) {
        self.buf >>= n;
        self.have -= n;
    }

    #[inline(always)]
    fn take(&mut self, n: u32) -> u32 {
        let v = (self.buf & ((1 << n) - 1)) as u32;
        self.drop(n);
        v
    }

    fn bit(&self) -> u64 {
        self.at as u64 * 8 - u64::from(self.have)
    }

    fn check(&self) -> Result<()> {
        if self.bit() > self.data.len() as u64 * 8 { Err(bad("cut short")) } else { Ok(()) }
    }
}

// A table entry: bits 0-7 code length, 8-15 extra bits, 16-29 value, 30-31 kind.
// Zero means no such code.
const VALUE: u32 = 0;
const LITERAL: u32 = 1 << 30;
const END: u32 = 2 << 30;
const MORE: u32 = 3 << 30;
const KIND: u32 = 3 << 30;

const fn ranges<const N: usize>(mut base: u32, step: usize, first: usize) -> [u32; N] {
    let mut t = [0; N];
    let mut i = 0;
    while i < N {
        let extra = if i < first { 0 } else { (i - first) / step + 1 };
        t[i] = VALUE | base << 16 | (extra as u32) << 8;
        base += 1 << extra;
        i += 1;
    }
    t
}

const LENGTHS: [u32; 29] = {
    let mut t = ranges(3, 4, 8);
    t[28] = 258 << 16;
    t
};
const DISTANCES: [u32; 30] = {
    ranges(0, 2, 4) // one less than the distance, to fit 15 bits
};
const LIT_BITS: u32 = 11;
const DIST_BITS: u32 = 9;

fn literal_entry(i: usize) -> u32 {
    match i {
        0..256 => LITERAL | (i as u32) << 16,
        256 => END,
        257..286 => LENGTHS[i - 257],
        _ => 0,
    }
}

struct Table {
    entries: Vec<u32>,
    bits: u32,
}

impl Table {
    /// Builds a two-level table. `None` if the lengths are not a valid code.
    fn build(&mut self, lens: &[u8], bits: u32, entry: impl Fn(usize) -> u32) -> Option<()> {
        let mut count = [0u32; 16];
        lens.iter().for_each(|l| count[*l as usize] += 1);
        count[0] = 0;
        let mut next = [0u32; 17];
        for l in 1..=15 {
            next[l + 1] = (next[l] + count[l]) << 1;
        }
        let used: u32 = count.iter().sum();
        let max = (1..=15).rev().find(|l| count[*l] > 0).unwrap_or(0) as u32;
        let left = 32768i64 - (1..=15).map(|l| i64::from(count[l]) << (15 - l)).sum::<i64>();
        // zlib allows one incomplete case: a single code of one bit, or none.
        if left < 0 || left > 0 && !(used == 0 || used == 1 && max == 1) {
            return None;
        }
        self.bits = bits;
        self.entries.clear();
        self.entries.resize(1 << bits, 0);
        for (i, l) in lens.iter().enumerate().filter(|(_, l)| **l > 0) {
            let l = u32::from(*l);
            let code = next[l as usize].reverse_bits() >> (32 - l);
            next[l as usize] += 1;
            let e = entry(i);
            let e = if e == 0 && i != 0 { 0 } else { e | l };
            if l <= bits {
                for at in (code as usize..1 << bits).step_by(1 << l) {
                    self.entries[at] = e;
                }
            } else {
                let low = code as usize & ((1 << bits) - 1);
                if self.entries[low] == 0 {
                    let at = self.entries.len();
                    self.entries.resize(at + (1 << (max - bits)), 0);
                    self.entries[low] = MORE | (at as u32) << 16 | (max - bits) << 8 | bits;
                }
                let at = (self.entries[low] >> 16 & 0x3fff) as usize;
                for k in ((code >> bits) as usize..1 << (max - bits)).step_by(1 << (l - bits)) {
                    self.entries[at + k] = e;
                }
            }
        }
        Some(())
    }

    /// The entry for the next code. Its length counts from the start.
    #[inline(always)]
    fn get(&self, buf: u64) -> u32 {
        let e = self.entries[buf as usize & ((1 << self.bits) - 1)];
        if e & KIND != MORE {
            return e;
        }
        let k = (buf >> self.bits) as usize & ((1 << (e >> 8 & 0xff)) - 1);
        self.entries[(e >> 16 & 0x3fff) as usize + k]
    }
}

struct Tables {
    lit: Table,
    dist: Table,
    pre: Table,
    /// Whether these are the fixed codes. Blocks with those can be tiny.
    fixed: bool,
}

impl Tables {
    fn new() -> Self {
        let t = || Table { entries: Vec::new(), bits: 0 };
        Tables { lit: t(), dist: t(), pre: t(), fixed: false }
    }

    fn fixed(&mut self) {
        if std::mem::replace(&mut self.fixed, true) {
            return;
        }
        let mut l = [8u8; 288];
        l[144..256].fill(9);
        l[256..280].fill(7);
        self.lit.build(&l, LIT_BITS, literal_entry).unwrap();
        self.dist.build(&[5; 32], DIST_BITS, |i| DISTANCES.get(i).copied().unwrap_or(0)).unwrap();
    }

    /// Reads the codes of a dynamic block. `None` if they are not valid.
    fn dynamic(&mut self, b: &mut Bits) -> Option<()> {
        const ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];
        b.fill();
        let (lits, dists, pres) = (b.take(5) as usize + 257, b.take(5) as usize + 1, b.take(4) as usize + 4);
        if lits > 286 || dists > 30 {
            return None;
        }
        let mut pre = [0u8; 19];
        for (i, at) in ORDER[..pres].iter().enumerate() {
            if i == 12 {
                b.fill();
            }
            pre[*at] = b.take(3) as u8;
        }
        self.pre.build(&pre, 7, |i| LITERAL | (i as u32) << 16)?;
        if pre.iter().filter(|l| **l > 0).count() < 2 {
            return None;
        }
        let mut lens = [0u8; 316];
        let mut i = 0;
        while i < lits + dists {
            b.fill();
            let e = self.pre.get(b.buf);
            if e == 0 {
                return None;
            }
            b.drop(e & 0xff);
            let (v, n) = match e >> 16 & 0x3fff {
                16 if i == 0 => return None,
                16 => (lens[i - 1], 3 + b.take(2) as usize),
                17 => (0, 3 + b.take(3) as usize),
                18 => (0, 11 + b.take(7) as usize),
                v => (v as u8, 1),
            };
            if i + n > lits + dists {
                return None;
            }
            lens[i..i + n].fill(v);
            i += n;
        }
        if lens[256] == 0 {
            return None;
        }
        self.fixed = false;
        self.lit.build(&lens[..lits], LIT_BITS, literal_entry)?;
        self.dist.build(&lens[lits..lits + dists], DIST_BITS, |i| DISTANCES[i])
    }
}

/// Where a gzip member ends inside a piece, and what its trailer says.
struct Trailer {
    at: usize,
    crc: u32,
    size: u32,
}

/// What a decoder writes: bytes, or also markers when it does not know the window.
trait Symbol: Copy + From<u8> {
    /// A piece ends when its output reaches this. The queues count pieces, so
    /// this bounds memory.
    const MOST: usize;
    /// Whether it can end inside a block. The codes of a guess are lost by the
    /// time it is used, so that has to end before the block.
    const INSIDE: bool;
    /// Replaces the markers.
    fn bytes(from: &[Self], window: &[u8]) -> Result<Vec<u8>>;
}

impl Symbol for u8 {
    const MOST: usize = 1 << 20;
    const INSIDE: bool = true;
    fn bytes(from: &[u8], _: &[u8]) -> Result<Vec<u8>> {
        Ok(from.to_vec())
    }
}

impl Symbol for u16 {
    // What is left is decoded in order, which was as fast for logs of 9:1.
    const MOST: usize = 2 << 20;
    const INSIDE: bool = false;
    fn bytes(from: &[u16], window: &[u8]) -> Result<Vec<u8>> {
        // Bytes from before the start of the stream do not exist.
        let missing = WINDOW - window.len();
        let mut wrong = false;
        let mut raw = Vec::with_capacity(from.len());
        for c in from.chunks(64) {
            // Most stretches hold no markers, and then only need narrowing.
            if c.iter().fold(0, |a, b| a | b) < MARK {
                raw.extend(c.iter().map(|c| *c as u8));
                continue;
            }
            raw.extend(c.iter().map(|c| {
                if *c < MARK {
                    return *c as u8;
                }
                let known = window.get(usize::from(*c & !MARK).wrapping_sub(missing));
                wrong |= known.is_none();
                known.copied().unwrap_or(0)
            }));
        }
        if wrong { Err(bad("a reference to before the start")) } else { Ok(raw) }
    }
}

struct Piece<S> {
    start: u64,
    end: u64,
    /// What came before, or a marker for each byte of it, then the output.
    out: Vec<S>,
    /// Where the output starts.
    from: usize,
    /// Where the unfinished member starts, if that is in this piece.
    member: usize,
    /// If the piece ends inside a block, whether that is the last of its member.
    inside: Option<bool>,
    trailers: Vec<Trailer>,
    /// Nothing follows.
    last: bool,
}

/// The length of a gzip header.
fn header(d: &[u8]) -> Result<usize> {
    let short = || bad("cut short");
    if d.len() < 10 || d[..3] != [0x1f, 0x8b, 8] || d[3] & 0xe0 != 0 {
        return Err(bad("not a gzip header"));
    }
    let mut at = 10;
    if d[3] & 4 != 0 {
        let n = d.get(at..at + 2).ok_or_else(short)?;
        at += 2 + usize::from(u16::from_le_bytes([n[0], n[1]]));
    }
    for flag in [8, 16] {
        if d[3] & flag != 0 {
            at += d.get(at..).ok_or_else(short)?.iter().position(|c| *c == 0).ok_or_else(short)? + 1;
        }
    }
    if d[3] & 2 != 0 {
        let sum = crc32fast::hash(d.get(..at).ok_or_else(short)?) as u16;
        if *d.get(at..at + 2).ok_or_else(short)? != sum.to_le_bytes() {
            return Err(bad("a damaged header"));
        }
        at += 2;
    }
    if at > d.len() { Err(short()) } else { Ok(at) }
}

/// Stands in for a window that is not known yet.
fn markers() -> Vec<u16> {
    let mut out = Vec::with_capacity(WINDOW + PIECE * 5);
    out.extend((0..WINDOW as u16).map(|i| MARK | i));
    out
}

/// Whether a stored block can have its length at `at`, with only zeros in the
/// three bits before, and is followed by something that looks like a block.
fn stored(data: &[u8], at: usize, t: &mut Tables) -> bool {
    let len = |at: usize| {
        let h = data.get(at..at + 4)?;
        let n = u16::from_le_bytes([h[0], h[1]]);
        (n == !u16::from_le_bytes([h[2], h[3]])).then_some(usize::from(n))
    };
    let Some(n) = len(at).filter(|_| data[at - 1] >> 5 == 0) else { return false };
    let next = at + 4 + n;
    match data.get(next).map(|b| b & 7) {
        Some(0 | 1) => len(next + 1).is_some(),
        Some(4 | 5) => t.dynamic(&mut Bits::new(data, next as u64 * 8 + 3)).is_some(),
        _ => false,
    }
}

/// Decodes blocks from `start` until one that a search from `stop` would find.
/// `out` holds what came before. `inside` is that of the piece before, whose
/// codes are still in `t`.
fn decode<S: Symbol>(
    data: &[u8],
    start: u64,
    stop: u64,
    mut inside: Option<bool>,
    t: &mut Tables,
    mut out: Vec<S>,
) -> Result<Piece<S>> {
    let from = out.len();
    let most = from + S::MOST;
    // Without this, blocks and members without output could go on to the end.
    let far = stop.saturating_add(PIECE as u64 * 8);
    let mut member = 0;
    let mut trailers = Vec::new();
    let mut b = Bits::new(data, start);
    loop {
        b.fill();
        b.check()?;
        let at = b.bit();
        let size = out.len();
        let (last, coded) = if let Some(last) = inside.take() {
            (last, true)
        } else {
            // A stored block can start on any of several bits. A search finds the last.
            let len_at = (at + 3).div_ceil(8);
            let end = match b.buf & 7 {
                4 if at >= stop => Some(at),
                0 if len_at * 8 - 3 >= stop && stored(data, len_at as usize, t) => Some(len_at * 8 - 3),
                _ if size >= most || at >= far => Some(at),
                _ => None,
            };
            if let Some(end) = end {
                return Ok(Piece { start, end, out, from, member, inside, trailers, last: false });
            }
            let last = b.take(1) == 1;
            let kind = b.take(2);
            match kind {
                0 => {
                    b.drop(b.have % 8);
                    let at = (b.bit() / 8) as usize;
                    let h = data.get(at..at + 4).ok_or_else(|| bad("cut short"))?;
                    let (n, inverse) = (u16::from_le_bytes([h[0], h[1]]), u16::from_le_bytes([h[2], h[3]]));
                    if n != !inverse {
                        return Err(bad("a damaged stored block"));
                    }
                    let raw = data.get(at + 4..at + 4 + usize::from(n)).ok_or_else(|| bad("cut short"))?;
                    out.extend(raw.iter().map(|c| S::from(*c)));
                    b = Bits::new(data, (at + 4 + raw.len()) as u64 * 8);
                }
                1 => t.fixed(),
                2 => t.dynamic(&mut b).ok_or_else(|| bad("damaged codes"))?,
                _ => return Err(bad("a damaged block")),
            }
            (last, kind != 0)
        };
        if coded && !block(&mut b, t, &mut out, member, most)? {
            let (end, inside) = if S::INSIDE { (b.bit(), Some(last)) } else { (at, None) };
            if !S::INSIDE {
                if size == from {
                    return Err(bad("a large block"));
                }
                out.truncate(size);
            }
            return Ok(Piece { start, end, out, from, member, inside, trailers, last: false });
        }
        if last {
            let at = b.bit().div_ceil(8) as usize;
            let h = data.get(at..at + 8).ok_or_else(|| bad("cut short"))?;
            trailers.push(Trailer {
                at: out.len() - from,
                crc: u32::from_le_bytes(h[..4].try_into().unwrap()),
                size: u32::from_le_bytes(h[4..].try_into().unwrap()),
            });
            member = out.len();
            let rest = &data[at + 8..];
            if rest.is_empty() {
                let end = data.len() as u64 * 8;
                return Ok(Piece { start, end, out, from, member, inside, trailers, last: true });
            }
            b = Bits::new(data, (at + 8 + header(rest)?) as u64 * 8);
        }
    }
}

/// Decodes a block up to its end, or until `out` reaches `most`, which gives
/// `false`. Nothing may refer to before `member`.
fn block<S: Symbol>(b: &mut Bits, t: &Tables, out: &mut Vec<S>, member: usize, most: usize) -> Result<bool> {
    while out.len() < most {
        if b.at > b.data.len() + 8 {
            return Err(bad("cut short"));
        }
        b.fill();
        let mut e = t.lit.get(b.buf);
        // 56 bits hold two literals and one more code of up to 15 bits.
        for _ in 0..2 {
            if e & KIND != LITERAL {
                break;
            }
            b.drop(e & 0xff);
            out.push(S::from((e >> 16) as u8));
            e = t.lit.get(b.buf);
        }
        if e & 0xff == 0 {
            return Err(bad("an unknown code"));
        }
        if e & KIND == LITERAL {
            continue;
        }
        b.drop(e & 0xff);
        if e & KIND == END {
            return b.check().map(|()| true);
        }
        b.fill();
        let len = ((e >> 16 & 0x3fff) + b.take(e >> 8 & 0xff)) as usize;
        let e = t.dist.get(b.buf);
        if e & 0xff == 0 {
            return Err(bad("an unknown distance"));
        }
        b.drop(e & 0xff);
        b.fill();
        let dist = ((e >> 16 & 0x7fff) + b.take(e >> 8 & 0xff)) as usize + 1;
        if dist > out.len() - member {
            return Err(bad("a reference to before the start"));
        }
        // A copy may read what it wrote: each round doubles what can be copied.
        let from = out.len() - dist;
        let mut left = len;
        while left > 0 {
            let n = left.min(out.len() - from);
            out.extend_from_within(from..from + n);
            left -= n;
        }
    }
    Ok(false)
}

/// Four code lengths of three bits each, as the share of all codes they use, in 128ths.
const SHARES: [u16; 4096] = {
    let mut t = [0; 4096];
    let mut i = 0;
    while i < 4096 * 4 {
        let l = (i / 4) >> (i % 4 * 3) & 7;
        if l > 0 {
            t[i / 4] += 128 >> l;
        }
        i += 1;
    }
    t
};

/// The first bit in `from..to` that looks like a dynamic or stored block, of
/// which the last bit it can start on. `from` is the start of a byte.
fn find(data: &[u8], from: u64, to: u64, t: &mut Tables) -> Option<u64> {
    let word = |at: usize| Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().unwrap()));
    // Each round tests the starts in six bytes.
    for at in ((from / 8) as usize..to.div_ceil(8) as usize).step_by(6) {
        let w = word(at)?;
        // Bytes that are zero here are the inverse of the byte two further on.
        // Two in a row may be the length of a stored block.
        let same = !(word(at + 1)? ^ word(at + 3)?);
        let zero = same.wrapping_sub(0x0101_0101_0101_0101) & !same & 0x8080_8080_8080_8080;
        let mut end = to;
        let mut found = None;
        if zero & zero >> 8 != 0
            && let Some(k) = (0..6).find(|k| stored(data, at + k + 1, t))
        {
            let start = (at + k) as u64 * 8 + 5;
            if start < to {
                (end, found) = (start, Some(start));
            }
        }
        // Bit i is set if a block at bit i is dynamic, not the last, and has code counts in range.
        let ones = |n: u32| w >> n & w >> (n + 1) & w >> (n + 2) & w >> (n + 3);
        let mut maybe = w >> 2 & !(w >> 1) & !w & !ones(4) & !ones(9) & ((1 << 48) - 1);
        while maybe != 0 {
            let i = maybe.trailing_zeros();
            maybe &= maybe - 1;
            let start = at as u64 * 8 + u64::from(i);
            if start >= end {
                break;
            }
            // The first code must be complete, which rules out most.
            let Some(lens) = word(((start + 17) / 8) as usize) else { break };
            let count = (w >> (i + 13) & 15) + 4;
            let lens = lens >> ((start + 17) % 8) & ((1 << (count * 3)) - 1);
            let share: u16 = (0..5).map(|k| SHARES[(lens >> (k * 12)) as usize & 4095]).sum();
            if share == 128 && t.dynamic(&mut Bits::new(data, start + 3)).is_some() {
                return Some(start);
            }
        }
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Replaces the markers and splits checksums at the ends of members.
fn resolve<S: Symbol>(p: Piece<S>, window: &[u8]) -> Resolved {
    let raw = S::bytes(&p.out[p.from..], window)?;
    let mut parts = Vec::new();
    let mut at = 0;
    for end in p.trailers.iter().map(|t| t.at).chain([raw.len()]) {
        let mut h = crc32fast::Hasher::new();
        h.update(&raw[at..end]);
        parts.push(h);
        at = end;
    }
    Ok((raw, parts, p.trailers))
}

/// What the data after `p` can refer to.
fn window_after<S: Symbol>(p: &Piece<S>, before: &[u8]) -> Result<Vec<u8>> {
    let from = p.out.len().saturating_sub(WINDOW).max(p.from - before.len()).max(p.member);
    S::bytes(&p.out[from..], before)
}

type Resolved = Result<(Vec<u8>, Vec<crc32fast::Hasher>, Vec<Trailer>)>;

/// Queues `p` for `output` and moves the window past it.
fn pass<S: Symbol + Send + 'static>(
    p: Piece<S>,
    window: &mut Arc<Vec<u8>>,
    tx: &SyncSender<Receiver<Resolved>>,
) -> Result<()> {
    let next = Arc::new(window_after(&p, window)?);
    let before = std::mem::replace(window, next);
    let (one, resolved) = sync_channel(1);
    rayon::spawn(move || drop(one.send(resolve(p, &before))));
    tx.send(resolved).map_err(|_| Error::other("unpacking stopped"))
}

/// Sends resolved pieces on and checks the checksum of each member.
fn output(rx: Receiver<Receiver<Resolved>>, mut send: impl FnMut(Vec<u8>) -> Result<()>) -> Result<()> {
    let mut crc = crc32fast::Hasher::new();
    let mut size = 0u32;
    for piece in rx {
        let (raw, parts, trailers) = piece.recv().map_err(|_| Error::other("a worker stopped"))??;
        let mut from = 0;
        let ends = trailers.iter().map(Some).chain([None]);
        for (part, end) in parts.iter().zip(ends) {
            crc.combine(part);
            let to = end.map_or(raw.len(), |t| t.at);
            size = size.wrapping_add((to - from) as u32);
            from = to;
            if let Some(t) = end
                && (std::mem::take(&mut crc).finalize() != t.crc || std::mem::take(&mut size) != t.size)
            {
                return Err(bad("wrong checksum"));
            }
        }
        if !raw.is_empty() {
            send(raw)?;
        }
    }
    Ok(())
}

/// Unpacks `data` and passes the output on in order. `piece` is the number of
/// compressed bytes per job.
pub fn gunzip(data: &[u8], piece: usize, send: impl FnMut(Vec<u8>) -> Result<()> + Send) -> Result<()> {
    let count = data.len().div_ceil(piece);
    let first = header(data)? as u64 * 8;
    // The last piece runs to the end of the data.
    let edge = |i: usize| if i >= count { u64::MAX } else { (i * piece) as u64 * 8 };
    let (tx, rx) = sync_channel::<Receiver<Resolved>>(4);

    std::thread::scope(|s| {
        let sender = s.spawn(move || output(rx, send));
        let mut at = first;
        let mut done = false;
        let mut inside = None;
        let mut window: Arc<Vec<u8>> = Arc::default();
        let mut tables = Tables::new();
        let mut index = 0;
        // More would only fill memory: hashing is slower than this.
        let result = ordered::run_ahead(
            count,
            2,
            Tables::new,
            |t, i| {
                let start = if i == 0 { Some(first) } else { find(data, edge(i), edge(i + 1), t) };
                // A wrong guess usually fails to decode, which is no error yet.
                Ok(start.and_then(|s| decode(data, s, edge(i + 1), None, t, markers()).ok()))
            },
            |guess| {
                index += 1;
                let mut guess = guess.filter(|p| p.start == at);
                // One block can cover several pieces, which then have no work left.
                while !done && (at < edge(index) || inside.is_some()) {
                    if let Some(p) = guess.take() {
                        (at, done) = (p.end, p.last);
                        pass(p, &mut window, &tx)?;
                    } else {
                        let p = decode(data, at, edge(index), inside, &mut tables, window.to_vec())?;
                        (at, done, inside) = (p.end, p.last, p.inside);
                        pass(p, &mut window, &tx)?;
                    }
                }
                Ok(())
            },
        );
        drop(tx);
        // If sending failed, that is the reason decoding stopped.
        sender.join().map_err(|_| Error::other("unpacking failed"))?.and(result)?;
        if done { Ok(()) } else { Err(bad("cut short")) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::{Compress, Compression, FlushCompress, GzBuilder};
    use std::io::{Read, Write};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// Text, noise, runs and long repeats, so all kinds of blocks appear.
    fn sample(r: &mut Rng, size: usize) -> Vec<u8> {
        let words: Vec<Vec<u8>> =
            (0..300).map(|_| (0..1 + r.below(12)).map(|_| b'a' + r.below(26) as u8).collect()).collect();
        let mut v = Vec::new();
        while v.len() < size {
            match r.below(12) {
                0 => (0..r.below(400_000)).for_each(|_| v.push(r.next() as u8)),
                1 => v.extend(std::iter::repeat_n(r.next() as u8, r.below(200_000))),
                2 if v.len() > 40_000 => {
                    let from = v.len() - 1 - r.below(33_000);
                    let n = r.below(v.len() - from);
                    v.extend_from_within(from..from + n);
                }
                _ => (0..r.below(20_000)).for_each(|_| {
                    v.extend(&words[r.below(300).min(r.below(300))]);
                    v.push(b' ');
                }),
            }
        }
        v.truncate(size);
        v
    }

    fn ours(z: &[u8], piece: usize) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        gunzip(z, piece, |p| {
            out.extend(p);
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn matches_zlib() {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        for round in 0..150 {
            let mut raw = Vec::new();
            let mut z = Vec::new();
            for _ in 0..1 + r.below(3) {
                let size = [0, 1, 40_000, 700_000, 3_000_000][r.below(5)];
                let part = sample(&mut r, size);
                let level = Compression::new(r.below(10) as u32);
                let mut e: GzEncoder<_> = GzBuilder::new().filename("name").comment("note").write(Vec::new(), level);
                for c in part.chunks(1 + r.below(400_000)) {
                    e.write_all(c).unwrap();
                    if r.below(3) == 0 {
                        e.flush().unwrap();
                    }
                }
                z.extend(e.finish().unwrap());
                raw.extend(part);
            }
            let piece = [z.len().div_ceil(5000).max(20), 3000, 20_000, 100_000, PIECE][r.below(5)];
            assert!(ours(&z, piece).unwrap() == raw, "round {round}");

            // Damage has to be noticed whenever zlib notices it.
            for _ in 0..4 {
                let mut hurt = z.clone();
                match r.below(4) {
                    0 => hurt.truncate(r.below(z.len())),
                    1 => hurt.push(0),
                    2 => {
                        let at = r.below(z.len());
                        hurt.drain(at..z.len().min(at + 9));
                    }
                    _ => {
                        let at = r.below(z.len());
                        hurt[at] ^= 1 << r.below(8);
                    }
                }
                assert!(ours(&hurt, piece).ok() == zlib(&hurt), "damaged round {round}");
            }
        }
    }

    fn zlib(z: &[u8]) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        flate2::read::MultiGzDecoder::new(z).read_to_end(&mut out).ok().map(|_| out)
    }

    /// A member around `blocks`, which gets a last, empty block.
    fn member(blocks: &[u8], raw: &[u8]) -> Vec<u8> {
        let sum = crc32fast::hash(raw).to_le_bytes();
        let size = (raw.len() as u32).to_le_bytes();
        [&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255], blocks, &[3, 0], &sum, &size].concat()
    }

    fn deflate(raw: &[u8], before: &[u8]) -> Vec<u8> {
        let mut c = Compress::new(Compression::new(6), false);
        c.set_dictionary(before).unwrap();
        let mut z = Vec::with_capacity(raw.len() + 1000);
        c.compress_vec(raw, &mut z, FlushCompress::Sync).unwrap();
        z
    }

    /// Stored blocks have to be found, or their data is decoded on one thread.
    #[test]
    fn finds_stored_blocks() {
        let mut r = Rng(5);
        let raw: Vec<u8> = (0..4_000_000).map(|_| r.next() as u8).collect();
        let mut blocks = Vec::new();
        for c in raw.chunks(50_000) {
            let n = c.len() as u16;
            // Bits 3 to 7 mean nothing. A start counts as found only if 5 to 7 are zero.
            blocks.extend([r.below(4) as u8 * 8]);
            blocks.extend([n.to_le_bytes(), (!n).to_le_bytes()].concat());
            blocks.extend(c);
        }
        let z = member(&blocks, &raw);
        assert!(ours(&z, PIECE).unwrap() == raw);
        let mut t = Tables::new();
        for i in 1..z.len() / PIECE {
            let edge = |i: usize| (i * PIECE) as u64 * 8;
            let found = find(&z, edge(i), edge(i + 1), &mut t).unwrap();
            let before = find(&z, edge(i - 1), edge(i), &mut t).unwrap();
            assert_eq!(decode(&z, before, edge(i), None, &mut t, markers()).unwrap().end, found);
        }
    }

    /// `gunzip` decodes in `take` too, and a panic there must not leave the workers waiting.
    #[test]
    fn a_panic_in_take() {
        let take = |i| if i == 3 { panic!("on purpose") } else { Ok(()) };
        assert!(ordered::run(1000, || (), |(), i| Ok(i), take).is_err());
    }

    /// Blocks without output must not make every thread read to the end.
    #[test]
    fn empty_blocks() {
        let text = b"some words that come again".repeat(900);
        // Four times a fixed block with only its end.
        let empty = (0..4).fold(0u64, |v, i| v | 0b10 << (10 * i)).to_le_bytes()[..5].repeat(200_000);
        let unit = [&deflate(&text, b"")[..], &empty].concat();
        let z = member(&unit.repeat(4), &text.repeat(4));
        assert!(ours(&z, PIECE).unwrap() == text.repeat(4));
        let mut t = Tables::new();
        let p = decode(&z, 80, 1000, None, &mut t, markers()).unwrap();
        assert!(!p.last && p.end < (2 * PIECE) as u64 * 8);
    }

    /// Pieces stay small however much they grow, so that a few of them fit in memory.
    #[test]
    fn high_ratio() {
        let line = b"the same line again and again\n".repeat(600_000);
        for raw in [vec![0; 60_000_000], [&line[..], &vec![7; 9_000_000], &line].concat()] {
            let mut e = GzEncoder::new(Vec::new(), Compression::new(6));
            e.write_all(&raw).unwrap();
            let z = e.finish().unwrap();
            for piece in [100, 5000, PIECE] {
                let mut out = Vec::new();
                gunzip(&z, piece, |p| {
                    assert!(p.len() < u16::MOST + 65536);
                    out.extend(p);
                    Ok(())
                })
                .unwrap();
                assert!(out == raw);
            }
        }
    }

    /// A member cannot refer to what is before it, although that is known here.
    #[test]
    fn refuses_to_look_before_a_member() {
        let text = b"some words that come again".repeat(9);
        let alone = member(&deflate(&text, b""), &text);
        let refers = member(&deflate(&text, &text), &text);
        assert!(ours(&[&alone[..], &alone].concat(), PIECE).unwrap() == [&text[..], &text].concat());
        for z in [refers.clone(), [alone, refers].concat()] {
            for piece in [30, PIECE] {
                assert!(zlib(&z).is_none() && ours(&z, piece).is_err());
            }
        }
    }

    /// Slow and failing receivers must not leave a thread waiting for ever.
    #[test]
    fn slow_and_stopped_receivers() {
        let raw = sample(&mut Rng(3), 12_000_000);
        let zeros = vec![0; 80_000_000];
        for raw in [raw, zeros] {
            let mut e = GzEncoder::new(Vec::new(), Compression::new(6));
            e.write_all(&raw).unwrap();
            let z = e.finish().unwrap();
            for stop in [0, 1, 5, usize::MAX] {
                let mut count = 0;
                let r = gunzip(&z, 10_000, |_| {
                    if count == stop {
                        return Err(Error::other("stopped"));
                    }
                    if count == 0 {
                        // Long enough for every queue to fill.
                        std::thread::sleep(std::time::Duration::from_millis(300));
                    }
                    count += 1;
                    Ok(())
                });
                assert_eq!(
                    r.map_err(|e| e.to_string()),
                    if stop == usize::MAX { Ok(()) } else { Err("stopped".into()) }
                );
            }
            // An error in the data while the receiver is slow.
            let slow = |_| {
                std::thread::sleep(std::time::Duration::from_millis(1));
                Ok(())
            };
            assert!(gunzip(&z[..z.len() / 2], 10_000, slow).is_err());
        }
    }
}
