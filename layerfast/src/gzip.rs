//! Gzip written in blocks that can be packed and unpacked at the same time.
//!
//! The blob is one ordinary gzip member. Each 1 MiB of tar is compressed on its
//! own and ends on a byte boundary. An empty second member holds the length of
//! each piece in its extra field, as eStargz does for its index. Other tools
//! skip it.
use crate::dense;
use crate::pack::CHUNK;
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use std::io::{Error, ErrorKind, Result};

pub const HEADER: [u8; 10] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
const MAGIC: &[u8; 4] = b"LFX1";
/// What follows the extra field: an empty deflate stream, its CRC and size.
const EMPTY: [u8; 10] = [3, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const LEVEL: u32 = 6;

fn bad(why: &str) -> Error {
    Error::new(ErrorKind::InvalidData, format!("gzip: {why}"))
}

pub struct Deflater(Compress);

impl Deflater {
    pub fn new() -> Self {
        let level = std::env::var("LAYERFAST_LEVEL").ok().and_then(|l| l.parse().ok());
        Deflater(Compress::new(Compression::new(level.unwrap_or(LEVEL)), false))
    }

    pub fn chunk(&mut self, raw: &[u8], last: bool) -> Result<Vec<u8>> {
        if dense::few_repeats(raw) {
            // Short repeats do not count there, so both ways are tried on 24 KiB.
            // Bytes below 5 bits repeat by chance, but further apart than that.
            let part = std::array::from_fn::<_, 6, _>(|i| &raw[(raw.len() - 4096) / 5 * i..][..4096]).concat();
            let coded = dense::deflate(&part, false).len();
            if coded * 8 > part.len() * 5 && coded * 1000 <= self.search(&part, false)?.len() * 1005 {
                return Ok(dense::deflate(raw, last));
            }
        }
        self.search(raw, last)
    }

    fn search(&mut self, raw: &[u8], last: bool) -> Result<Vec<u8>> {
        let z = &mut self.0;
        z.reset();
        let flush = if last { FlushCompress::Finish } else { FlushCompress::Full };
        let mut out = Vec::with_capacity(raw.len() / 2 + 64);
        loop {
            if out.capacity() - out.len() < 64 {
                out.reserve(raw.len() / 2 + 64);
            }
            let status = z.compress_vec(&raw[z.total_in() as usize..], &mut out, flush).map_err(Error::other)?;
            let done = if last {
                status == Status::StreamEnd
            } else {
                z.total_in() as usize == raw.len() && out.len() < out.capacity()
            };
            if done {
                return Ok(out);
            }
        }
    }
}

#[derive(Default)]
pub struct Index {
    crc: crc32fast::Hasher,
    raw: u64,
    lens: Vec<u32>,
}

impl Index {
    pub fn add(&mut self, crc: u32, raw: usize, small: usize) {
        self.crc.combine(&crc32fast::Hasher::new_with_initial_len(crc, raw as u64));
        self.raw += raw as u64;
        self.lens.push(small as u32);
    }

    /// The end of the first member, and the index if it fits an extra field.
    pub fn finish(self) -> Vec<u8> {
        let crc = self.crc.finalize();
        let mut out = crc.to_le_bytes().to_vec();
        out.extend((self.raw as u32).to_le_bytes());
        let body = self.lens.len() * 4 + 4 + 8 + 4 + 4;
        if body + 4 > usize::from(u16::MAX) {
            return out;
        }
        out.extend([0x1f, 0x8b, 8, 4, 0, 0, 0, 0, 0, 0xff]);
        out.extend((body as u16 + 4).to_le_bytes());
        out.extend(b"LF");
        out.extend((body as u16).to_le_bytes());
        self.lens.iter().for_each(|l| out.extend(l.to_le_bytes()));
        out.extend(crc.to_le_bytes());
        out.extend(self.raw.to_le_bytes());
        out.extend((self.lens.len() as u32).to_le_bytes());
        out.extend(MAGIC);
        out.extend(EMPTY);
        out
    }
}

/// Where each piece of a blob written by [`Index`] starts and ends.
pub struct Pieces {
    pub ranges: Vec<std::ops::Range<usize>>,
    pub raw: u64,
    pub crc: u32,
}

impl Pieces {
    pub fn raw_len(&self, i: usize) -> usize {
        (self.raw - i as u64 * CHUNK as u64).min(CHUNK as u64) as usize
    }
}

/// Finds the index of a blob. Anything out of place gives `None`, and the blob
/// is then read as plain gzip.
pub fn pieces(blob: &[u8]) -> Option<Pieces> {
    let rest = blob.strip_prefix(&HEADER)?.len();
    let b = blob.strip_suffix(&EMPTY)?.strip_suffix(MAGIC)?;
    let u32_at = |i: usize| b.get(i..i + 4).map(|v| u32::from_le_bytes(v.try_into().unwrap()));
    let count = u32_at(b.len().checked_sub(4)?)? as usize;
    let raw_at = b.len() - 12;
    let raw = u64::from_le_bytes(b.get(raw_at..raw_at + 8)?.try_into().ok()?);
    let crc = u32_at(raw_at - 4)?;
    let lens = (raw_at - 4).checked_sub(count.checked_mul(4)?)?;
    let member = lens.checked_sub(16)?;
    if count == 0 || rest == 0 || raw.div_ceil(CHUNK as u64) != count as u64 {
        return None;
    }
    if b.get(member..member + 4)? != [0x1f, 0x8b, 8, 4] || b.get(member + 12..member + 14)? != b"LF" {
        return None;
    }
    let mut at = HEADER.len();
    let mut ranges = Vec::with_capacity(count);
    for i in 0..count {
        let len = u32_at(lens + i * 4)? as usize;
        ranges.push(at..at.checked_add(len)?);
        at += len;
    }
    // The first member's CRC and size sit between the last piece and the index.
    if at + 8 != member || u32_at(at)? != crc || u32_at(at + 4)? != raw as u32 {
        return None;
    }
    Some(Pieces { ranges, raw, crc })
}

pub struct Inflater(Decompress);

impl Inflater {
    pub fn new() -> Self {
        Inflater(Decompress::new(false))
    }

    pub fn chunk(&mut self, small: &[u8], raw_len: usize, last: bool) -> Result<Vec<u8>> {
        let z = &mut self.0;
        z.reset(false);
        // One spare byte, so output beyond the promised length shows.
        let mut out = Vec::with_capacity(raw_len + 1);
        let mut status = Status::Ok;
        while (z.total_in() as usize) < small.len() && status != Status::StreamEnd {
            let before = (z.total_in(), z.total_out());
            status = z
                .decompress_vec(&small[z.total_in() as usize..], &mut out, FlushDecompress::Sync)
                .map_err(Error::other)?;
            if before == (z.total_in(), z.total_out()) {
                break;
            }
        }
        let ended = status == Status::StreamEnd;
        if out.len() != raw_len || z.total_in() as usize != small.len() || ended != last {
            return Err(bad("a piece does not match the index"));
        }
        Ok(out)
    }
}
