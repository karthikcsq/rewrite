//! Fast deflate for data without repeats, such as model weights and archives.
//!
//! Level 6 spends about 15 ms on each MiB looking for repeats, and here finds
//! none. Coding each byte by how common it is, or storing it, gives the same
//! size. Only integers decide, so every machine writes the same blob.

/// Bytes that share a code. About what zlib uses, so the codes follow changes in
/// the data as well as its do, and block starts are as easy to find.
const BLOCK: usize = 16384;
/// Four codes and 7 waiting bits fit 64 bits.
const LONGEST: u8 = 14;
const END: usize = 256;

/// Whether fewer than 1 in 125 strings of 8 bytes occur twice. One is looked up per 16 bytes:
/// the one whose first two bytes score highest, so that two copies tend to pick
/// the same one. Other data shows its repeats early and leaves.
pub fn few_repeats(raw: &[u8]) -> bool {
    const STEP: usize = 16;
    if raw.len() < 65536 {
        return false;
    }
    let mut seen = [0u64; 1 << 14];
    let mut repeats = 0;
    let most = raw.len() / 2000;
    for (i, start) in (0..raw.len() - STEP - 7).step_by(STEP).enumerate() {
        let (one, two) = (&raw[start..start + STEP], &raw[start + 1..start + STEP + 1]);
        let mut best = 0;
        for i in 0..STEP {
            let score = u16::from_le_bytes([one[i], two[i]]).wrapping_mul(0x9e37);
            best = best.max(score & !15 | i as u16);
        }
        let at = start + usize::from(best & 15);
        let string = u64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
        let slot = (string.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 44) as usize;
        let bit = 1 << (slot % 64);
        if seen[slot / 64] & bit != 0 {
            repeats += 1;
            // Different strings share one of the 2^20 slots this often.
            if repeats > most + ((i * i) >> 21) {
                return false;
            }
        }
        seen[slot / 64] |= bit;
    }
    true
}

/// Huffman code lengths, none above `longest`.
fn lengths<const N: usize>(mut counts: [u32; N], longest: u8) -> [u8; N] {
    loop {
        // Leaves in order, then the nodes above them, which come in order too.
        let mut leaves = [0; N];
        let mut n = 0;
        for (i, c) in counts.iter().enumerate().filter(|(_, c)| **c > 0) {
            leaves[n] = c << 9 | i as u32;
            n += 1;
        }
        leaves[..n].sort_unstable();
        let mut weight = [0; 1024];
        weight.iter_mut().zip(&leaves[..n]).for_each(|(w, l)| *w = l >> 9);
        let mut parent = [0; 1024];
        let (mut leaf, mut node) = (0, n);
        for new in n..2 * n - 1 {
            for _ in 0..2 {
                let next =
                    if leaf < n && (node == new || weight[leaf] <= weight[node]) { &mut leaf } else { &mut node };
                parent[*next] = new;
                weight[new] += weight[*next];
                *next += 1;
            }
        }
        let mut depth = [0; 1024];
        for i in (0..2 * n - 2).rev() {
            depth[i] = depth[parent[i]] + 1;
        }
        if depth[..n].iter().all(|d| *d <= longest) {
            let mut lens = [0; N];
            leaves[..n].iter().zip(depth).for_each(|(l, d)| lens[(l & 511) as usize] = d);
            return lens;
        }
        // Flatter counts give shorter codes.
        counts = counts.map(|c| c.div_ceil(2));
    }
}

/// The code of each symbol, first bit lowest, and its length.
fn codes<const N: usize>(lens: &[u8; N]) -> [(u16, u8); N] {
    let mut next = [0u16; 16];
    lens.iter().filter(|l| **l > 0).for_each(|l| next[usize::from(*l) + 1] += 1);
    (1..16).for_each(|l| next[l] = (next[l] + next[l - 1]) << 1);
    lens.map(|l| {
        let code = next[usize::from(l)];
        next[usize::from(l)] += 1;
        if l == 0 { (0, 0) } else { (code.reverse_bits() >> (16 - l), l) }
    })
}

/// Bits all symbols take together.
fn size<const N: usize>(counts: &[u32; N], lens: &[u8; N]) -> usize {
    counts.iter().zip(lens).map(|(c, l)| *c as usize * usize::from(*l)).sum()
}

struct Bits {
    out: Vec<u8>,
    at: usize,
    buf: u64,
    have: u32,
}

impl Bits {
    #[inline(always)]
    fn put(&mut self, (bits, n): (u16, u8)) {
        self.buf |= u64::from(bits) << self.have;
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
        self.put((0, 3));
        self.align();
        let len = raw.len() as u16;
        self.put((len, 16));
        self.put((!len, 16));
        self.flush();
        self.out[self.at..self.at + raw.len()].copy_from_slice(raw);
        self.at += raw.len();
    }

    /// One block, coded if that saves 0.5%. Stored bytes unpack faster.
    fn block(&mut self, raw: &[u8]) {
        let mut counts = [0; 257];
        raw.iter().for_each(|b| counts[usize::from(*b)] += 1);
        counts[END] = 1;
        let lens = lengths(counts, LONGEST);
        // The lengths are coded too. Two distance codes, which are not used,
        // make up the shortest valid list.
        let list = lens.iter().chain(&[1, 1]);
        let mut counts2 = [0; 19];
        list.clone().for_each(|l| counts2[usize::from(*l)] += 1);
        let lens2 = lengths(counts2, 7);
        if (size(&counts, &lens) + size(&counts2, &lens2)) / 8 + 10 >= raw.len() - raw.len() / 200 {
            return self.stored(raw);
        }
        // A block with 257 literal codes, 2 distance codes and 19 length codes.
        self.put((0b100 | 1 << 8 | 15 << 13, 16));
        self.put((1, 1));
        for i in [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15] {
            self.put((lens2[i].into(), 3));
            self.flush();
        }
        let codes2 = codes(&lens2);
        for l in list {
            self.put(codes2[usize::from(*l)]);
            self.flush();
        }
        let codes = codes(&lens);
        let (fours, rest) = raw.as_chunks::<4>();
        for four in fours {
            four.iter().for_each(|b| self.put(codes[usize::from(*b)]));
            self.flush();
        }
        for i in rest.iter().map(|b| usize::from(*b)).chain([END]) {
            self.put(codes[i]);
            self.flush();
        }
    }
}

/// Raw deflate that ends on a byte boundary, as zlib writes with a full flush.
/// It is never more than 6 bytes per block and 6 at the end above `raw`.
pub fn deflate(raw: &[u8], last: bool) -> Vec<u8> {
    let most = raw.len() + raw.len().div_ceil(BLOCK) * 6 + 6;
    let mut bits = Bits { out: vec![0; most + 8], at: 0, buf: 0, have: 0 };
    raw.chunks(BLOCK).for_each(|b| bits.block(b));
    if last {
        // An empty block with the fixed code, marked as the last.
        bits.put((0b011, 10));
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
        for longest in [9, LONGEST] {
            let lens = lengths(counts, longest);
            let room: u32 = lens.iter().filter(|l| **l > 0).map(|l| 1 << (longest - l)).sum();
            assert!(lens.iter().all(|l| *l <= longest) && room == 1 << longest);
        }
    }

    #[test]
    fn finds_repeats() {
        let mut r = 1;
        let noise = bytes(&mut r, CHUNK, 256, 1.0);
        assert!(few_repeats(&noise) && few_repeats(&noise[..65536]) && !few_repeats(&noise[..65535]));
        assert!(few_repeats(&bytes(&mut r, CHUNK, 256, 1.05)));
        for part in [&[0][..], &[0xff], b"some text\n", &noise[..20_000]] {
            assert!(!few_repeats(&part.repeat(CHUNK / part.len())));
            // 5% of it anywhere is enough.
            let mut mixed = noise.clone();
            let at = random(&mut r) as usize % (CHUNK * 9 / 10);
            mixed[at..].iter_mut().zip(part.iter().cycle()).take(CHUNK / 20).for_each(|(m, p)| *m = *p);
            assert!(!few_repeats(&mixed));
        }
    }

    /// Numbers whose high bytes hardly change are no reason for larger blobs.
    #[test]
    fn numbers_stay_small() {
        let mut r = 3;
        let (mut sum, mut walk) = (0u32, 0f32);
        let sorted = (0..CHUNK / 4).flat_map(|_| {
            sum += random(&mut r) as u32 % 16384;
            sum.to_le_bytes()
        });
        let sorted: Vec<u8> = sorted.collect();
        let floats = (0..CHUNK / 4).flat_map(|_| {
            walk += (random(&mut r) % 2001) as f32 / 1e5 - 0.01;
            walk.to_le_bytes()
        });
        for raw in [&sorted, &floats.collect()] {
            let mut z = flate2::Compress::new(flate2::Compression::new(6), false);
            let mut level6 = Vec::with_capacity(2 * CHUNK);
            z.compress_vec(raw, &mut level6, flate2::FlushCompress::Full).unwrap();
            for small in [deflate(raw, false), Deflater::new().chunk(raw, false).unwrap()] {
                assert!(small.len() * 1000 < level6.len() * 1005, "{} {}", small.len(), level6.len());
            }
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
