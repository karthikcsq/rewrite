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
use std::sync::mpsc::{Receiver, sync_channel};

const WINDOW: usize = 32768;
const MARK: u16 = 0x8000;
/// Compressed bytes per piece.
pub const PIECE: usize = 256 << 10;
/// A piece that grows past this stops early and is finished in order.
const LARGE: usize = 16 << 20;
/// No block of a sane encoder grows past this.
const HUGE: usize = 256 << 20;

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
}

impl Tables {
    fn new() -> Self {
        let t = || Table { entries: Vec::new(), bits: 0 };
        Tables { lit: t(), dist: t(), pre: t() }
    }

    fn fixed(&mut self) {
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

struct Piece {
    start: u64,
    end: u64,
    /// `WINDOW` markers, then the output.
    out: Vec<u16>,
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
        at += 2;
    }
    if at > d.len() { Err(short()) } else { Ok(at) }
}

/// Decodes blocks from `start` until one that a search from `stop` would find.
fn decode(data: &[u8], start: u64, stop: u64, t: &mut Tables) -> Result<Piece> {
    let mut out: Vec<u16> = Vec::with_capacity(WINDOW + PIECE * 5);
    out.extend((0..WINDOW as u16).map(|i| MARK | i));
    let mut trailers = Vec::new();
    let mut b = Bits::new(data, start);
    loop {
        b.fill();
        b.check()?;
        let at = b.bit();
        if at >= stop && b.buf & 7 == 4 || at > start && out.len() > LARGE {
            return Ok(Piece { start, end: at, out, trailers, last: false });
        }
        let last = b.take(1) == 1;
        match b.take(2) {
            0 => {
                b.drop(b.have % 8);
                let at = (b.bit() / 8) as usize;
                let h = data.get(at..at + 4).ok_or_else(|| bad("cut short"))?;
                let (n, inverse) = (u16::from_le_bytes([h[0], h[1]]), u16::from_le_bytes([h[2], h[3]]));
                if n != !inverse {
                    return Err(bad("a damaged stored block"));
                }
                let raw = data.get(at + 4..at + 4 + usize::from(n)).ok_or_else(|| bad("cut short"))?;
                out.extend(raw.iter().map(|c| u16::from(*c)));
                b = Bits::new(data, (at + 4 + raw.len()) as u64 * 8);
            }
            1 => {
                t.fixed();
                block(&mut b, t, &mut out)?;
            }
            2 => {
                t.dynamic(&mut b).ok_or_else(|| bad("damaged codes"))?;
                block(&mut b, t, &mut out)?;
            }
            _ => return Err(bad("a damaged block")),
        }
        if last {
            let at = b.bit().div_ceil(8) as usize;
            let h = data.get(at..at + 8).ok_or_else(|| bad("cut short"))?;
            trailers.push(Trailer {
                at: out.len() - WINDOW,
                crc: u32::from_le_bytes(h[..4].try_into().unwrap()),
                size: u32::from_le_bytes(h[4..].try_into().unwrap()),
            });
            let rest = &data[at + 8..];
            if rest.is_empty() {
                return Ok(Piece { start, end: data.len() as u64 * 8, out, trailers, last: true });
            }
            b = Bits::new(data, (at + 8 + header(rest)?) as u64 * 8);
        }
    }
}

fn block(b: &mut Bits, t: &Tables, out: &mut Vec<u16>) -> Result<()> {
    let limit = out.len() + HUGE;
    loop {
        if out.len() > limit || b.at > b.data.len() + 8 {
            return Err(bad("a damaged block"));
        }
        b.fill();
        let mut e = t.lit.get(b.buf);
        // 56 bits hold two literals and one more code of up to 15 bits.
        for _ in 0..2 {
            if e & KIND != LITERAL {
                break;
            }
            b.drop(e & 0xff);
            out.push((e >> 16 & 0xff) as u16);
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
            return b.check();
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
        let from = out.len() - dist;
        if dist >= len {
            out.extend_from_within(from..from + len);
        } else {
            for i in from..from + len {
                out.push(out[i]);
            }
        }
    }
}

/// The first bit in `from..to` that looks like a dynamic block.
fn find(data: &[u8], from: u64, to: u64, t: &mut Tables) -> Option<u64> {
    let mut bit = from;
    while bit < to {
        let at = (bit / 8) as usize;
        let w = u64::from_le_bytes(data.get(at..at + 8)?.try_into().unwrap());
        // Test each start in this byte for: not last, dynamic, code counts in range.
        for shift in (bit % 8) as u32..8 {
            let v = w >> shift;
            if v & 7 == 4 && v >> 3 & 31 < 30 && v >> 8 & 31 < 30 {
                let start = at as u64 * 8 + u64::from(shift);
                if start < to && t.dynamic(&mut Bits::new(data, start + 3)).is_some() {
                    return Some(start);
                }
            }
        }
        bit = at as u64 * 8 + 8;
    }
    None
}

/// Replaces the markers and splits checksums at the ends of members.
fn resolve(p: Piece, window: &[u8]) -> Resolved {
    // Bytes from before the start of the stream do not exist.
    let missing = WINDOW - window.len();
    let mut wrong = false;
    let raw: Vec<u8> = p.out[WINDOW..]
        .iter()
        .map(|c| {
            if *c < MARK {
                return *c as u8;
            }
            let i = usize::from(*c & !MARK);
            if i < missing {
                wrong = true;
                return 0;
            }
            window[i - missing]
        })
        .collect();
    if wrong {
        return Err(bad("a reference to before the start"));
    }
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

/// The last 32 KiB of output after `p`.
fn window_after(p: &Piece, before: &[u8]) -> Vec<u8> {
    let missing = WINDOW - before.len();
    let raw = p.out.len() - WINDOW;
    let from = p.out.len() - WINDOW.min(raw + before.len());
    let known = |c: &u16| {
        if *c < MARK {
            *c as u8
        } else {
            before.get(usize::from(*c & !MARK).wrapping_sub(missing)).copied().unwrap_or(0)
        }
    };
    p.out[from..].iter().map(known).collect()
}

type Resolved = Result<(Vec<u8>, Vec<crc32fast::Hasher>, Vec<Trailer>)>;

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
    let (tx, rx) = sync_channel::<Receiver<Resolved>>(ordered::threads());

    std::thread::scope(|s| {
        let sender = s.spawn(move || output(rx, send));
        let mut at = first;
        let mut done = false;
        let mut window: Arc<Vec<u8>> = Arc::default();
        let mut tables = Tables::new();
        let mut index = 0;
        let result = ordered::run(
            count,
            Tables::new,
            |t, i| {
                let start = if i == 0 { Some(first) } else { find(data, edge(i), edge(i + 1), t) };
                // A wrong guess usually fails to decode, which is no error yet.
                Ok(start.and_then(|s| decode(data, s, edge(i + 1), t).ok()))
            },
            |guess| {
                index += 1;
                let mut guess = guess.filter(|p| p.start == at);
                // One block can cover several pieces, which then have no work left.
                while !done && at < edge(index) {
                    let p = match guess.take() {
                        Some(p) => p,
                        None => decode(data, at, edge(index), &mut tables)?,
                    };
                    (at, done) = (p.end, p.last);
                    let next = Arc::new(window_after(&p, &window));
                    let before = std::mem::replace(&mut window, next);
                    let (one, resolved) = sync_channel(1);
                    rayon::spawn(move || drop(one.send(resolve(p, &before))));
                    tx.send(resolved).map_err(|_| Error::other("unpacking stopped"))?;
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
    use flate2::{Compression, GzBuilder};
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
                0 => (0..r.below(90_000)).for_each(|_| v.push(r.next() as u8)),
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
            let piece = [3000, 20_000, 100_000, PIECE][r.below(4)];
            assert!(ours(&z, piece).unwrap() == raw, "round {round}");

            // Damage has to be noticed whenever zlib notices it.
            let mut hurt = z.clone();
            match r.below(3) {
                0 => hurt.truncate(r.below(z.len())),
                1 => hurt.push(0),
                _ => {
                    let at = r.below(z.len());
                    hurt[at] ^= 1 << r.below(8);
                }
            }
            if let Ok(out) = ours(&hurt, piece) {
                let mut want = Vec::new();
                flate2::read::MultiGzDecoder::new(&hurt[..]).read_to_end(&mut want).unwrap();
                assert!(out == want, "damaged round {round}");
            }
        }
    }
}
