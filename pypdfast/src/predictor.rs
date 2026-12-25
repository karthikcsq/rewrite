//! PNG row filters and the TIFF horizontal predictor.
//!
//! Rows are split into whole pixels of B bytes and a remainder. The pixel loops
//! exist for the sizes images use, and `*_rest` handles every other byte.
use crate::simd::{I16s, U8s};

#[inline(always)]
fn load<const B: usize>(pixel: &[u8; B]) -> u64 {
    let mut bytes = [0; 8];
    bytes[..B].copy_from_slice(pixel);
    u64::from_le_bytes(bytes)
}

#[inline(always)]
fn store<const B: usize>(pixel: &mut [u8; B], value: u64) {
    pixel.copy_from_slice(&value.to_le_bytes()[..B]);
}

/// Calls a pixel loop for the given size. Evaluates to the bytes it handled.
macro_rules! by_size {
    ($bpp:expr, $function:ident($($argument:expr),*)) => {
        match $bpp {
            1 => $function::<1>($($argument),*),
            2 => $function::<2>($($argument),*),
            3 => $function::<3>($($argument),*),
            4 => $function::<4>($($argument),*),
            6 => $function::<6>($($argument),*),
            8 => $function::<8>($($argument),*),
            _ => 0,
        }
    };
}

fn sub<const B: usize>(src: &[u8], dst: &mut [u8]) -> usize {
    let (src, dst) = (src.as_chunks::<B>().0, dst.as_chunks_mut::<B>().0);
    let mut left = U8s::new(0);
    for (s, d) in src.iter().zip(dst.iter_mut()) {
        left = left.add(U8s::new(load(s)));
        store(d, left.pixel());
    }
    dst.len() * B
}

fn sub_rest(src: &[u8], dst: &mut [u8], bpp: usize, from: usize) {
    for i in from..dst.len() {
        let left = if i >= bpp { dst[i - bpp] } else { 0 };
        dst[i] = src[i].wrapping_add(left);
    }
}

fn average<const B: usize>(src: &[u8], up: &[u8], dst: &mut [u8]) -> usize {
    let (src, up, dst) = (src.as_chunks::<B>().0, up.as_chunks::<B>().0, dst.as_chunks_mut::<B>().0);
    let mut left = U8s::new(0);
    for ((s, u), d) in src.iter().zip(up).zip(dst.iter_mut()) {
        left = left.average(U8s::new(load(u))).add(U8s::new(load(s)));
        store(d, left.pixel());
    }
    dst.len() * B
}

fn average_rest(src: &[u8], up: &[u8], dst: &mut [u8], bpp: usize, from: usize) {
    for i in from..dst.len() {
        let left = if i >= bpp { dst[i - bpp] as u16 } else { 0 };
        dst[i] = src[i].wrapping_add(((left + up[i] as u16) / 2) as u8);
    }
}

/// The decoded pixel. a is left, b is up, c is up-left.
///
/// With t = 3c - a - b, the Paeth predictor is min(a, b) if max(a, b) <= t,
/// max(a, b) if t <= min(a, b), and c otherwise. Each pixel waits for the one
/// before it, and this form keeps that wait short.
#[inline(always)]
fn paeth_step(a: I16s, b: I16s, c: I16s, src: I16s) -> I16s {
    let t = c.add(c).add(c).sub(b).sub(a);
    let (low, high) = (a.min(b), a.max(b));
    let guess = high.if_greater(t, t.if_greater(low, c, high), low);
    guess.add(src).low_byte()
}

fn paeth<const B: usize>(src: &[u8], up: &[u8], dst: &mut [u8]) -> usize {
    let (src, up, dst) = (src.as_chunks::<B>().0, up.as_chunks::<B>().0, dst.as_chunks_mut::<B>().0);
    let (mut a, mut c) = (I16s::new(0), I16s::new(0));
    for ((s, u), d) in src.iter().zip(up).zip(dst.iter_mut()) {
        let b = I16s::new(load(u));
        a = paeth_step(a, b, c, I16s::new(load(s)));
        store(d, a.pixel());
        c = b;
    }
    dst.len() * B
}

/// Two Paeth rows at once, the second one pixel behind the first: its "up" is
/// the pixel the first row has just produced.
fn paeth_pair<const B: usize>(src: [&[u8]; 2], up: &[u8], dst: [&mut [u8]; 2]) -> usize {
    let [s1, s2] = src.map(|row| row.as_chunks::<B>().0);
    let [d1, d2] = dst.map(|row| row.as_chunks_mut::<B>().0);
    let up = up.as_chunks::<B>().0;
    let n = d1.len();
    if n == 0 {
        return 0;
    }
    let zero = I16s::new(0);
    let mut c1 = I16s::new(load(&up[0]));
    let mut a1 = paeth_step(zero, c1, zero, I16s::new(load(&s1[0])));
    store(&mut d1[0], a1.pixel());
    let (mut a2, mut c2) = (zero, zero);
    let ahead = s1[1..].iter().zip(&up[1..]).zip(&mut d1[1..]);
    let behind = s2[..n - 1].iter().zip(&mut d2[..n - 1]);
    for (((s1, u), d1), (s2, d2)) in ahead.zip(behind) {
        let b2 = a1;
        a2 = paeth_step(a2, b2, c2, I16s::new(load(s2)));
        store(d2, a2.pixel());
        c2 = b2;
        let b1 = I16s::new(load(u));
        a1 = paeth_step(a1, b1, c1, I16s::new(load(s1)));
        store(d1, a1.pixel());
        c1 = b1;
    }
    a2 = paeth_step(a2, a1, c2, I16s::new(load(&s2[n - 1])));
    store(&mut d2[n - 1], a2.pixel());
    n * B
}

fn paeth_rest(src: &[u8], up: &[u8], dst: &mut [u8], bpp: usize, from: usize) {
    for i in from..dst.len() {
        let b = up[i] as i32;
        let (a, c) = if i >= bpp { (dst[i - bpp] as i32, up[i - bpp] as i32) } else { (0, 0) };
        let t = 3 * c - a - b;
        let (low, high) = (a.min(b), a.max(b));
        let guess = if high <= t {
            low
        } else if t <= low {
            high
        } else {
            c
        };
        dst[i] = src[i].wrapping_add(guess as u8);
    }
}

/// Undo the PNG filters. `data` is rows of a filter byte and n bytes, `out` is
/// rows of n bytes. Returns the number of rows done, which is short of all of
/// them if a filter byte is not a PNG filter.
pub fn png_unfilter(data: &[u8], out: &mut [u8], n: usize, bpp: usize) -> usize {
    let zeros = vec![0; n];
    let rows = out.len() / n;
    let mut row = 0;
    while row < rows {
        let (above, rest) = out.split_at_mut(row * n);
        let up = if row == 0 { &zeros[..] } else { &above[(row - 1) * n..] };
        let (dst, below) = rest.split_at_mut(n);
        let line = &data[row * (n + 1)..][..n + 1];
        let src = &line[1..];
        match line[0] {
            0 => dst.copy_from_slice(src),
            1 => {
                let done = by_size!(bpp, sub(src, dst));
                sub_rest(src, dst, bpp, done);
            }
            2 => {
                for ((d, s), u) in dst.iter_mut().zip(src).zip(up) {
                    *d = s.wrapping_add(*u);
                }
            }
            3 => {
                let done = by_size!(bpp, average(src, up, dst));
                average_rest(src, up, dst, bpp, done);
            }
            4 => {
                let next = data.get((row + 1) * (n + 1)..(row + 2) * (n + 1));
                if let Some([4, src2 @ ..]) = next {
                    let dst2 = &mut below[..n];
                    let done = by_size!(bpp, paeth_pair([src, src2], up, [&mut *dst, &mut *dst2]));
                    paeth_rest(src, up, dst, bpp, done);
                    paeth_rest(src2, dst, dst2, bpp, done);
                    row += 1;
                } else {
                    let done = by_size!(bpp, paeth(src, up, dst));
                    paeth_rest(src, up, dst, bpp, done);
                }
            }
            _ => return row,
        }
        row += 1;
    }
    rows
}

/// Undo the TIFF predictor for 8-bit samples. The last row may be short.
pub fn tiff_unpredict(data: &[u8], out: &mut [u8], n: usize, bpp: usize) {
    for (src, dst) in data.chunks(n).zip(out.chunks_mut(n)) {
        let done = by_size!(bpp, sub(src, dst));
        sub_rest(src, dst, bpp, done);
    }
}
