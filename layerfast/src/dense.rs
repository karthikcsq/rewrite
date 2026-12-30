//! Fast deflate for data without repeats, such as model weights and archives.
//!
//! Level 6 spends about 15 ms on each MiB looking for repeats, and here finds
//! none. Coding each byte by how common it is, or storing it, gives the same
//! size. Only integers decide, so every machine writes the same blob.
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// The most a stored block can hold.
const BLOCK: usize = 65535;
/// Four codes and 7 waiting bits fit 64 bits.
const LONGEST: u8 = 14;
const END: usize = 256;

/// Whether at most 1% of the data repeats something in the 32 KiB before it.
/// One string of 4 bytes is looked up per 64: the one with the highest hash, so
/// that two copies tend to pick the same one. Other data shows its repeats
/// early, so this costs it about 0.1% of the time deflate takes. A layer made
/// to fool this gets a blob of up to its own size, which still unpacks right.
pub fn is_dense(raw: &[u8]) -> bool {
    const STEP: usize = 64;
    if raw.len() < BLOCK {
        return false;
    }
    let string = |i: usize| u32::from_le_bytes(raw[i..i + 4].try_into().unwrap());
    let mut seen = [0u32; 1024];
    let mut left = raw.len() / STEP / 100;
    for start in (0..raw.len() - STEP - 3).step_by(STEP) {
        let strings = raw[start..start + STEP + 3].windows(4).zip(0u32..);
        let hash = |s: &[u8]| (!u32::from_le_bytes(s.try_into().unwrap())).wrapping_mul(0x9e37_79b1);
        let best = strings.map(|(s, i)| hash(s) & !63 | i).max().unwrap();
        let at = start + (best & 63) as usize;
        let before = std::mem::replace(&mut seen[(best >> 14) as usize % 1024], at as u32) as usize;
        if at - before <= 32768 && string(at) == string(before) {
            if left == 0 {
                return false;
            }
            left -= 1;
        }
    }
    true
}

/// Huffman code lengths, none above `LONGEST`.
fn lengths(mut counts: [u32; 257]) -> [u8; 257] {
    loop {
        let mut heap: BinaryHeap<_> = (0..257).filter(|i| counts[*i] > 0).map(|i| Reverse((counts[i], i))).collect();
        let mut parent = [0; 513];
        let mut root = 256;
        while let (Some(Reverse(a)), Some(Reverse(b))) = (heap.pop(), heap.pop()) {
            root += 1;
            (parent[a.1], parent[b.1]) = (root, root);
            heap.push(Reverse((a.0 + b.0, root)));
        }
        let mut depth = [0; 513];
        for i in (0..root).rev().filter(|i| parent[*i] > 0) {
            depth[i] = depth[parent[i]] + 1;
        }
        let lens: [u8; 257] = depth[..257].try_into().unwrap();
        if lens.iter().all(|l| *l <= LONGEST) {
            return lens;
        }
        // Flatter counts give shorter codes.
        counts = counts.map(|c| c.div_ceil(2));
    }
}

/// The code of each symbol, first bit lowest.
fn codes(lens: &[u8; 257]) -> [u64; 257] {
    let mut codes = [0; 257];
    let mut next = 0u32;
    for l in 1..=LONGEST {
        next <<= 1;
        for i in (0..257).filter(|i| lens[*i] == l) {
            codes[i] = u64::from(next.reverse_bits() >> (32 - l));
            next += 1;
        }
    }
    codes
}

struct Bits {
    out: Vec<u8>,
    at: usize,
    buf: u64,
    have: u32,
}

impl Bits {
    #[inline(always)]
    fn put(&mut self, bits: u64, n: u8) {
        self.buf |= bits << self.have;
        self.have += u32::from(n);
    }

    /// Writes the whole bytes. Call before more than 63 bits wait.
    #[inline(always)]
    fn flush(&mut self) {
        self.out[self.at..self.at + 8].copy_from_slice(&self.buf.to_le_bytes());
        self.at += (self.have / 8) as usize;
        self.buf >>= self.have & !7;
        self.have %= 8;
    }

    /// Fills up the last byte.
    fn align(&mut self) {
        self.have = self.have.next_multiple_of(8);
        self.flush();
    }

    fn stored(&mut self, raw: &[u8]) {
        self.put(0, 3);
        self.align();
        let len = raw.len() as u16;
        self.put(u64::from(len) | u64::from(!len) << 16, 32);
        self.flush();
        self.out[self.at..self.at + raw.len()].copy_from_slice(raw);
        self.at += raw.len();
    }

    fn coded(&mut self, raw: &[u8], lens: &[u8; 257]) {
        // A block with 257 literal codes, 2 distance codes and all 19 lengths
        // of the code for lengths. That one has 4 bits for 0 to 15, and none
        // for 16 to 18, which come first.
        self.put(0b100 | 1 << 8 | 15 << 13, 17);
        self.put(0, 9);
        self.flush();
        for _ in 0..16 {
            self.put(4, 3);
            self.flush();
        }
        for l in lens.iter().chain(&[1, 1]) {
            self.put(u64::from(l.reverse_bits() >> 4), 4);
            self.flush();
        }
        let codes = codes(lens);
        let (fours, rest) = raw.as_chunks::<4>();
        for four in fours {
            four.iter().for_each(|b| self.put(codes[usize::from(*b)], lens[usize::from(*b)]));
            self.flush();
        }
        for i in rest.iter().map(|b| usize::from(*b)).chain([END]) {
            self.put(codes[i], lens[i]);
            self.flush();
        }
    }
}

/// Raw deflate that ends on a byte boundary, as zlib writes with a full flush.
/// It is never more than 6 bytes per block and 6 at the end above `raw`.
pub fn deflate(raw: &[u8], last: bool) -> Vec<u8> {
    let most = raw.len() + raw.len().div_ceil(BLOCK) * 6 + 6;
    let mut bits = Bits { out: vec![0; most + 8], at: 0, buf: 0, have: 0 };
    for block in raw.chunks(BLOCK) {
        let mut counts = [0; 257];
        block.iter().for_each(|b| counts[usize::from(*b)] += 1);
        counts[END] = 1;
        let lens = lengths(counts);
        let coded: usize = counts.iter().zip(&lens).map(|(c, l)| *c as usize * usize::from(*l)).sum();
        // With 139 bytes of code lengths. Stored bytes unpack faster, so a code
        // has to save 1%.
        if coded / 8 + 139 < block.len() / 100 * 99 { bits.coded(block, &lens) } else { bits.stored(block) }
    }
    if last {
        // An empty block with the fixed code, marked as the last.
        bits.put(0b011, 10);
        bits.align();
    } else if bits.have > 0 {
        bits.stored(&[]);
    }
    bits.out.truncate(bits.at);
    bits.out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gzip::{Deflater, HEADER, Index, Inflater, pieces};
    use crate::pack::CHUNK;
    use std::io::Read;

    fn random(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// Independent bytes, each value up to `skew` times rarer than the last.
    fn bytes(r: &mut u64, size: usize, values: usize, skew: f64) -> Vec<u8> {
        let mut table = Vec::new();
        let mut share = 65536.0;
        for _ in 0..values {
            table.extend(std::iter::repeat_n(random(r) as u8, share as usize + 1));
            share /= 1.0 + random(r) as f64 / u64::MAX as f64 * (skew - 1.0);
        }
        (0..size).map(|_| table[random(r) as usize % table.len()]).collect()
    }

    #[test]
    fn round_trips() {
        let mut r = 0x9e37_79b9_7f4a_7c15;
        for round in 0..1000 {
            let size = match round % 5 {
                0 => round / 5,
                1 => BLOCK - 5 + random(&mut r) as usize % 10,
                2 => CHUNK - round / 5,
                _ => random(&mut r) as usize % 200_000,
            };
            let (values, skew) = (1 + random(&mut r) as usize % 256, [1.0, 1.05, 1.5, 4.0][round / 5 % 4]);
            let raw = bytes(&mut r, size, values, skew);
            for last in [false, true] {
                let small = deflate(&raw, last);
                assert!(small.len() <= size + size.div_ceil(BLOCK) * 6 + 6, "round {round}");
                assert!(Inflater::new().chunk(&small, size, last).unwrap() == raw, "round {round}");
            }
        }
    }

    #[test]
    fn long_codes_are_cut() {
        let mut counts = [0; 257];
        let (mut a, mut b) = (1, 1);
        for c in &mut counts[235..] {
            *c = a;
            (a, b) = (b, a + b);
        }
        let lens = lengths(counts);
        let room: u32 = lens.iter().filter(|l| **l > 0).map(|l| 1 << (LONGEST - l)).sum();
        assert!(lens.iter().all(|l| *l <= LONGEST) && room == 1 << LONGEST);
    }

    #[test]
    fn picks_data_without_repeats() {
        let mut r = 1;
        let noise = bytes(&mut r, CHUNK, 256, 1.0);
        assert!(is_dense(&noise) && is_dense(&noise[..BLOCK]) && !is_dense(&noise[..BLOCK - 1]));
        assert!(is_dense(&bytes(&mut r, CHUNK, 256, 1.05)));
        for part in [&[0][..], &[0xff], b"some text\n", &noise[..20_000]] {
            assert!(!is_dense(&part.repeat(CHUNK / part.len())));
            // 5% of it anywhere is enough.
            let mut mixed = noise.clone();
            let at = random(&mut r) as usize % (CHUNK * 9 / 10);
            mixed[at..].iter_mut().zip(part.iter().cycle()).take(CHUNK / 20).for_each(|(m, p)| *m = *p);
            assert!(!is_dense(&mixed));
        }
    }

    #[test]
    fn whole_blobs() {
        let mut r = 7;
        let mut raw = bytes(&mut r, 2 * CHUNK, 256, 1.0);
        raw.extend(b"some text\n".repeat(CHUNK / 10 + 1));
        raw.truncate(3 * CHUNK);
        raw.extend(bytes(&mut r, 2 * CHUNK + 100_000, 256, 1.05));
        let (mut blob, mut index) = (HEADER.to_vec(), Index::default());
        for (i, c) in raw.chunks(CHUNK).enumerate() {
            let small = Deflater::new().chunk(c, i == 5).unwrap();
            index.add(crc32fast::hash(c), c.len(), small.len());
            blob.extend(small);
        }
        let end = blob.len() + 8;
        blob.extend(index.finish());

        let p = pieces(&blob).unwrap();
        let parts = p.ranges.iter().enumerate();
        let parts = parts.map(|(i, at)| Inflater::new().chunk(&blob[at.clone()], p.raw_len(i), i == 5).unwrap());
        assert!(parts.collect::<Vec<_>>().concat() == raw);
        for blob in [&blob[..], &blob[..end]] {
            let mut out = Vec::new();
            flate2::read::MultiGzDecoder::new(blob).read_to_end(&mut out).unwrap();
            assert!(out == raw);
            out.clear();
            crate::inflate::gunzip(blob, crate::inflate::PIECE, |p| {
                out.extend(p);
                Ok(())
            })
            .unwrap();
            assert!(out == raw);
        }
    }
}
