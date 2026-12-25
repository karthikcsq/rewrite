//! Tar headers, byte for byte as Go's `archive/tar` writes them for a layer.
use std::collections::BTreeMap;

pub const BLOCK: usize = 512;

pub struct Header<'a> {
    pub name: &'a [u8],
    pub link: &'a [u8],
    pub kind: u8,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub mtime: i64,
    pub dev: (u32, u32),
    pub capability: Option<&'a [u8]>,
}

fn is_ascii(s: &[u8]) -> bool {
    s.iter().all(|c| *c < 0x80)
}

fn to_ascii(s: &[u8]) -> Vec<u8> {
    s.iter().copied().filter(|c| *c < 0x80).collect()
}

fn fits_octal(width: usize, n: i64) -> bool {
    n >= 0 && n < 1 << ((width - 1) * 3)
}

fn put_octal(field: &mut [u8], n: i64) {
    let n = if fits_octal(field.len(), n) { n } else { 0 };
    let digits = field.len() - 1;
    field[..digits].copy_from_slice(format!("{n:0digits$o}").as_bytes());
}

fn put_str(field: &mut [u8], s: &[u8]) {
    let n = s.len().min(field.len());
    field[..n].copy_from_slice(&s[..n]);
    if s.len() > field.len() && field[n - 1] == b'/' {
        let end = s[..n - 1].iter().rposition(|c| *c != b'/').map_or(0, |i| i + 1);
        field[end] = 0;
    }
}

/// Where USTAR can split a name over 100 bytes into prefix and suffix.
fn split(name: &[u8]) -> Option<(&[u8], &[u8])> {
    let mut len = name.len();
    if len <= 100 || !is_ascii(name) {
        return None;
    } else if len > 156 {
        len = 156;
    } else if name[len - 1] == b'/' {
        len -= 1;
    }
    let i = name[..len].iter().rposition(|c| *c == b'/')?;
    let rest = name.len() - i - 1;
    if i == 0 || rest > 100 || rest == 0 || i > 155 {
        return None;
    }
    Some((&name[..i], &name[i + 1..]))
}

fn finish(b: &mut [u8]) {
    b[257..265].copy_from_slice(b"ustar\x0000");
    b[148..156].fill(b' ');
    let sum: u32 = b.iter().map(|c| u32::from(*c)).sum();
    b[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
}

fn record(out: &mut Vec<u8>, key: &str, value: &[u8]) {
    let body = key.len() + value.len() + 3;
    let mut size = body + body.to_string().len();
    size = body + size.to_string().len();
    out.extend_from_slice(format!("{size} {key}=").as_bytes());
    out.extend_from_slice(value);
    out.push(b'\n');
}

impl Header<'_> {
    /// Appends the header, with a PAX header before it if needed. `None` means
    /// the format cannot hold the values.
    pub fn write(&self, out: &mut Vec<u8>) -> Option<()> {
        let mut pax: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
        let mut ustar = true;
        let prefix = split(self.name);
        if !is_ascii(self.name) || self.name.len() > 100 {
            ustar &= prefix.is_some();
            pax.insert("path", self.name.to_vec());
        }
        if !is_ascii(self.link) || self.link.len() > 100 {
            ustar = false;
            pax.insert("linkpath", self.link.to_vec());
        }
        for (key, width, n) in [
            ("uid", 8, i64::from(self.uid)),
            ("gid", 8, i64::from(self.gid)),
            ("size", 12, self.size as i64),
            ("mtime", 12, self.mtime),
        ] {
            if !fits_octal(width, n) {
                ustar = false;
                pax.insert(key, n.to_string().into_bytes());
            }
        }
        if !fits_octal(8, self.dev.0.into()) || !fits_octal(8, self.dev.1.into()) {
            return None;
        }
        if let Some(c) = self.capability {
            ustar = false;
            pax.insert("SCHILY.xattr.security.capability", c.to_vec());
        }

        let mut name = self.name;
        if ustar {
            if let Some((_, suffix)) = prefix {
                name = suffix;
            }
        } else if !pax.is_empty() {
            let mut data = Vec::new();
            for (k, v) in &pax {
                record(&mut data, k, v);
            }
            let cut = self.name.iter().rposition(|c| *c == b'/').map_or(0, |i| i + 1);
            let mut short = self.name[..cut].to_vec();
            short.extend_from_slice(b"PaxHeaders.0/");
            short.extend_from_slice(&self.name[cut..]);
            short = to_ascii(&short);
            short.truncate(100);
            while short.last() == Some(&b'/') {
                short.pop();
            }
            let at = out.len();
            out.resize(at + BLOCK, 0);
            let b = &mut out[at..];
            put_str(&mut b[..100], &short);
            for r in [100..108, 108..116, 116..124, 136..148] {
                put_octal(&mut b[r], 0);
            }
            put_octal(&mut b[124..136], data.len() as i64);
            b[156] = b'x';
            finish(b);
            out.extend_from_slice(&data);
            out.resize(out.len().next_multiple_of(BLOCK), 0);
        }

        let at = out.len();
        out.resize(at + BLOCK, 0);
        let b = &mut out[at..];
        let ascii = (!ustar).then(|| (to_ascii(name), to_ascii(self.link)));
        let (name, link) = ascii.as_ref().map_or((name, self.link), |(n, l)| (n, l));
        put_str(&mut b[..100], name);
        put_str(&mut b[157..257], link);
        put_octal(&mut b[100..108], self.mode.into());
        put_octal(&mut b[108..116], self.uid.into());
        put_octal(&mut b[116..124], self.gid.into());
        put_octal(&mut b[124..136], self.size as i64);
        put_octal(&mut b[136..148], self.mtime);
        b[156] = self.kind;
        put_octal(&mut b[329..337], self.dev.0.into());
        put_octal(&mut b[337..345], self.dev.1.into());
        if ustar && let Some((p, _)) = prefix {
            b[345..345 + p.len()].copy_from_slice(p);
        }
        finish(b);
        Some(())
    }
}
