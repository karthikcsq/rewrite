//! Reads tar entries the way Go's `archive/tar` does. Forms that are rare in
//! layers, such as sparse files, are errors, and containerd's code gets them.
use crate::changes::unsupported;
use crate::header::BLOCK;
use std::collections::BTreeMap;
use std::io::{Error, ErrorKind, Result};
use std::ops::Range;
use std::sync::Arc;

/// Part of a decompressed piece, shared with the threads that write files.
pub type Slice = (Arc<Vec<u8>>, Range<usize>);

/// The decompressed stream, as pieces that arrive in order.
pub struct Input<I> {
    pieces: I,
    now: Arc<Vec<u8>>,
    at: usize,
}

fn eof() -> Error {
    Error::new(ErrorKind::UnexpectedEof, "the archive is cut short")
}

impl<I: Iterator<Item = Result<Arc<Vec<u8>>>>> Input<I> {
    pub fn new(pieces: I) -> Self {
        Input { pieces, now: Arc::default(), at: 0 }
    }

    /// False at the end of the stream.
    fn fill(&mut self) -> Result<bool> {
        while self.at == self.now.len() {
            match self.pieces.next() {
                Some(p) => (self.now, self.at) = (p?, 0),
                None => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Hands out up to `max` bytes without copying them.
    pub fn slice(&mut self, max: u64) -> Result<Slice> {
        if !self.fill()? {
            return Err(eof());
        }
        let n = ((self.now.len() - self.at) as u64).min(max) as usize;
        self.at += n;
        Ok((self.now.clone(), self.at - n..self.at))
    }

    fn read(&mut self, mut n: u64) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(n as usize);
        while n > 0 {
            let (p, r) = self.slice(n)?;
            n -= r.len() as u64;
            out.extend_from_slice(&p[r]);
        }
        Ok(out)
    }

    pub fn skip(&mut self, mut n: u64) -> Result<()> {
        while n > 0 {
            n -= self.slice(n)?.1.len() as u64;
        }
        Ok(())
    }

    pub fn drain(&mut self) -> Result<()> {
        while self.fill()? {
            self.at = self.now.len();
        }
        Ok(())
    }

    fn block(&mut self) -> Result<Option<Vec<u8>>> {
        if self.fill()? { self.read(BLOCK as u64).map(Some) } else { Ok(None) }
    }
}

pub struct Entry {
    pub kind: u8,
    pub name: Vec<u8>,
    pub link: Vec<u8>,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: (i64, i64),
    pub mtime: (i64, i64),
    pub dev: (u32, u32),
    pub xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

fn text(field: &[u8]) -> &[u8] {
    &field[..field.iter().position(|c| *c == 0).unwrap_or(field.len())]
}

fn number(field: &[u8]) -> Result<i64> {
    let bad = || unsupported("a malformed number in a tar header");
    if field[0] & 0x80 != 0 {
        let inv = if field[0] & 0x40 != 0 { 0xff } else { 0 };
        let mut x: u64 = 0;
        for (i, c) in field.iter().enumerate() {
            let c = (c ^ inv) & if i == 0 { 0x7f } else { 0xff };
            if x >> 56 != 0 {
                return Err(bad());
            }
            x = x << 8 | u64::from(c);
        }
        if x >> 63 != 0 {
            return Err(bad());
        }
        return Ok(if inv == 0xff { !(x as i64) } else { x as i64 });
    }
    let trim = |c: &u8| *c == b' ' || *c == 0;
    let Some(a) = field.iter().position(|c| !trim(c)) else { return Ok(0) };
    let b = field.iter().rposition(|c| !trim(c)).unwrap();
    let digits = std::str::from_utf8(text(&field[a..=b])).map_err(|_| bad())?;
    if digits.starts_with('+') {
        return Err(bad());
    }
    u64::from_str_radix(digits, 8).ok().and_then(|n| i64::try_from(n).ok()).ok_or_else(bad)
}

fn decimal(v: &[u8]) -> Result<i64> {
    std::str::from_utf8(v)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| unsupported("a malformed number in a PAX header"))
}

fn time(v: &[u8]) -> Result<(i64, i64)> {
    let bad = || unsupported("a malformed time in a PAX header");
    let dot = v.iter().position(|c| *c == b'.');
    let secs = decimal(&v[..dot.unwrap_or(v.len())])?;
    let frac = dot.map_or(&b""[..], |d| &v[d + 1..]);
    if !frac.iter().all(u8::is_ascii_digit) {
        return Err(bad());
    }
    let nanos = (0..9).fold(0, |n, i| n * 10 + frac.get(i).map_or(0, |c| i64::from(c - b'0')));
    if v.first() == Some(&b'-') && nanos > 0 {
        return Ok((secs - 1, 1_000_000_000 - nanos));
    }
    Ok((secs, nanos))
}

/// containerd stores times before 1970 or after 2262 as 0.
fn bound(t: (i64, i64)) -> (i64, i64) {
    if t.0 < 0 || t > (9_223_372_036, 854_775_807) { (0, 0) } else { t }
}

type Pax = BTreeMap<Vec<u8>, Vec<u8>>;

fn pax(mut b: &[u8]) -> Result<Pax> {
    let bad = || unsupported("a malformed PAX record");
    let mut out = Pax::new();
    while !b.is_empty() {
        let sp = b.iter().position(|c| *c == b' ').ok_or_else(bad)?;
        let n = decimal(&b[..sp])?;
        if n < 5 || n as u64 > b.len() as u64 || n as usize <= sp + 1 {
            return Err(bad());
        }
        let (rec, rest) = b.split_at(n as usize);
        let rec = rec[sp + 1..].strip_suffix(b"\n").ok_or_else(bad)?;
        let eq = rec.iter().position(|c| *c == b'=').filter(|e| *e > 0).ok_or_else(bad)?;
        let (k, v) = (&rec[..eq], &rec[eq + 1..]);
        let named = matches!(k, b"path" | b"linkpath" | b"uname" | b"gname");
        if k.starts_with(b"GNU.sparse.") || if named { v.contains(&0) } else { k.contains(&0) } {
            return Err(bad());
        }
        out.insert(k.to_vec(), v.to_vec());
        b = rest;
    }
    Ok(out)
}

/// The next entry, or `None` at the end of the archive.
pub fn next<I: Iterator<Item = Result<Arc<Vec<u8>>>>>(input: &mut Input<I>) -> Result<Option<Entry>> {
    let mut records = Pax::new();
    let (mut long_name, mut long_link) = (None, None);
    loop {
        let Some(b) = input.block()? else { return Ok(None) };
        if b.iter().all(|c| *c == 0) {
            return match input.block()? {
                Some(b) if b.iter().any(|c| *c != 0) => Err(unsupported("a stray zero block")),
                _ => Ok(None),
            };
        }
        let sum: u32 =
            b.iter().enumerate().map(|(i, c)| u32::from(if (148..156).contains(&i) { b' ' } else { *c })).sum();
        if number(&b[148..156])? != i64::from(sum) {
            return Err(unsupported("a wrong header checksum"));
        }
        let ustar = &b[257..263] == b"ustar\0" && &b[263..265] == b"00";
        let gnu = &b[257..265] == b"ustar  \0";
        if !ustar && !gnu || &b[508..512] == b"tar\0" {
            return Err(unsupported("an old tar variant"));
        }
        let kind = b[156];
        let size = u64::try_from(number(&b[124..136])?).map_err(|_| unsupported("a negative size"))?;
        if matches!(kind, b'x' | b'L' | b'K') {
            if size > 1 << 20 {
                return Err(unsupported("an oversized extended header"));
            }
            let data = input.read(size)?;
            input.skip(size.next_multiple_of(BLOCK as u64) - size)?;
            match kind {
                b'x' => records = pax(&data)?,
                b'L' => long_name = Some(text(&data).to_vec()),
                _ => long_link = Some(text(&data).to_vec()),
            }
            continue;
        }

        let mut name = text(&b[..100]).to_vec();
        if ustar && b[345] != 0 {
            name = [text(&b[345..500]), b"/", &name].concat();
        }
        let mut e = Entry {
            kind,
            name,
            link: text(&b[157..257]).to_vec(),
            mode: number(&b[100..108])? as u32,
            uid: 0,
            gid: 0,
            size,
            atime: (i64::MIN, 0),
            mtime: (number(&b[136..148])?, 0),
            dev: (0, 0),
            xattrs: Vec::new(),
        };
        let mut ids = [number(&b[108..116])?, number(&b[116..124])?];
        let dev = [number(&b[329..337])?, number(&b[337..345])?];
        if gnu && (b[345] != 0 || b[357] != 0) {
            e.atime = (number(&b[345..357])?, 0);
            number(&b[357..369])?;
            if b[345] == 0 {
                e.atime = (i64::MIN, 0);
            }
        }
        for (k, v) in records {
            if let Some(x) = k.strip_prefix(b"SCHILY.xattr.") {
                e.xattrs.push((x.to_vec(), v));
            } else if !v.is_empty() {
                match k.as_slice() {
                    b"path" => e.name = v,
                    b"linkpath" => e.link = v,
                    b"uid" => ids[0] = decimal(&v)?,
                    b"gid" => ids[1] = decimal(&v)?,
                    b"size" => {
                        e.size = decimal(&v)?.try_into().map_err(|_| unsupported("a negative size"))?;
                    }
                    b"mtime" => e.mtime = time(&v)?,
                    b"atime" => e.atime = time(&v)?,
                    b"ctime" => drop(time(&v)?),
                    _ => {}
                }
            }
        }
        e.name = long_name.filter(|n| !n.is_empty()).unwrap_or(e.name);
        e.link = long_link.filter(|n| !n.is_empty()).unwrap_or(e.link);
        if e.kind == 0 {
            e.kind = if e.name.ends_with(b"/") { b'5' } else { b'0' };
        }
        if !(b'0'..=b'6').contains(&e.kind) {
            return Err(unsupported(format!("tar entry type {:?}", e.kind as char)));
        }
        if e.kind != b'0' {
            e.size = 0;
        }
        let id = |n: i64| u32::try_from(n).map_err(|_| unsupported("an owner out of range"));
        (e.uid, e.gid, e.dev) = (id(ids[0])?, id(ids[1])?, (id(dev[0])?, id(dev[1])?));
        e.atime = bound(e.atime.max(e.mtime));
        e.mtime = bound(e.mtime);
        return Ok(Some(e));
    }
}
