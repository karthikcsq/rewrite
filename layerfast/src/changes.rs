//! What a layer changed, read from its overlayfs upper directory.
//!
//! The order and the rules are those of BuildKit's `util/overlay` and
//! containerd's `ChangeWriter`, so the tar comes out identical.
use crate::header::{BLOCK, Header};
use crate::sys::{self, Stat, lstat, lstat_opt, os};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::io::{Error, ErrorKind, Read, Result};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};

pub fn unsupported(why: impl Into<String>) -> Error {
    Error::new(ErrorKind::Unsupported, why.into())
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Changed,
    Deleted,
    /// Unchanged, but one of several names of a file that may have changed.
    Linked,
}

struct Event {
    kind: Kind,
    path: Vec<u8>,
    stat: Stat,
    link: Vec<u8>,
    capability: Option<Vec<u8>>,
}

/// A file as the lower layers show it. `dirs` lists the directories that merge
/// into it, topmost first.
struct Base {
    stat: Stat,
    path: PathBuf,
    dirs: Vec<PathBuf>,
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = Vec::with_capacity(dir.len() + name.len() + 1);
    if !dir.is_empty() {
        p.extend_from_slice(dir);
        p.push(b'/');
    }
    p.extend_from_slice(name);
    p
}

fn overlay_flag(p: &Path, attrs: &[Vec<u8>], flag: &str) -> Result<Option<Vec<u8>>> {
    for ns in ["trusted", "user"] {
        let key = format!("{ns}.overlay.{flag}");
        if attrs.iter().any(|a| a == key.as_bytes()) {
            return sys::lgetxattr(p, &key);
        }
    }
    Ok(None)
}

/// Rejects the overlayfs features that spread one file over several layers.
fn plain(p: &Path, attrs: &[Vec<u8>]) -> Result<()> {
    for flag in ["redirect", "metacopy"] {
        if overlay_flag(p, attrs, flag)?.is_some() {
            return Err(unsupported(format!("overlay.{flag} on {}", p.display())));
        }
    }
    Ok(())
}

fn is_opaque(p: &Path, attrs: &[Vec<u8>]) -> Result<bool> {
    Ok(overlay_flag(p, attrs, "opaque")?.is_some_and(|v| v == b"y"))
}

fn lookup(dirs: &[PathBuf], name: &[u8]) -> Result<Option<Base>> {
    let mut found: Option<Base> = None;
    for d in dirs {
        let path = d.join(os(name));
        let Some(stat) = lstat_opt(&path)? else { continue };
        if stat.is_whiteout() || (found.is_some() && !stat.is_dir()) {
            break;
        }
        let mut last = !stat.is_dir();
        if stat.is_dir() {
            let attrs = sys::llistxattr(&path)?;
            plain(&path, &attrs)?;
            last = is_opaque(&path, &attrs)?;
        }
        let base = found.get_or_insert_with(|| Base { stat, path: path.clone(), dirs: Vec::new() });
        if stat.is_dir() {
            base.dirs.push(path);
        }
        if last {
            break;
        }
    }
    Ok(found)
}

fn same_content(a: &Path, b: &Path) -> Result<bool> {
    let (mut a, mut b) = (std::fs::File::open(a)?, std::fs::File::open(b)?);
    let (mut x, mut y) = (Vec::new(), Vec::new());
    loop {
        x.clear();
        y.clear();
        (&mut a).take(1 << 20).read_to_end(&mut x)?;
        (&mut b).take(1 << 20).read_to_end(&mut y)?;
        if x != y {
            return Ok(false);
        }
        if x.is_empty() {
            return Ok(true);
        }
    }
}

/// containerd's test for an unchanged file. Contents are compared only when
/// both times are whole seconds, as they are after unpacking a layer.
fn same(base: &Base, stat: &Stat, path: &Path) -> Result<bool> {
    let b = &base.stat;
    if (b.mode, b.uid, b.gid, b.rdev) != (stat.mode, stat.uid, stat.gid, stat.rdev) {
        return Ok(false);
    }
    let cap = "security.capability";
    if sys::lgetxattr(&base.path, cap)?.unwrap_or_default() != sys::lgetxattr(path, cap)?.unwrap_or_default() {
        return Ok(false);
    }
    if stat.is_dir() {
        return Ok(true);
    }
    if b.size != stat.size || b.mtime != stat.mtime {
        return Ok(false);
    }
    if stat.mtime.1 != 0 {
        return Ok(true);
    }
    if stat.is_link() {
        return Ok(std::fs::read_link(&base.path)? == std::fs::read_link(path)?);
    }
    if stat.size == 0 {
        return Ok(true);
    }
    if stat.kind() != libc::S_IFREG {
        return Err(unsupported("comparing special files"));
    }
    same_content(&base.path, path)
}

fn event(path: Vec<u8>, stat: Stat, full: &Path, attrs: &[Vec<u8>]) -> Result<Event> {
    let link = if stat.is_link() { std::fs::read_link(full)?.into_os_string().into_vec() } else { Vec::new() };
    let cap = "security.capability";
    let capability = if attrs.iter().any(|a| a == cap.as_bytes()) {
        sys::lgetxattr(full, cap)?.filter(|c| !c.is_empty())
    } else {
        None
    };
    Ok(Event { kind: Kind::Changed, path, stat, link, capability })
}

fn deleted(path: Vec<u8>, stat: Stat) -> Event {
    Event { kind: Kind::Deleted, path, stat, link: Vec::new(), capability: None }
}

/// Says true once nobody waits for the result any more.
pub type Stop<'a> = &'a (dyn Fn() -> bool + Sync);

pub fn go_on(stop: Stop) -> Result<()> {
    if stop() { Err(Error::other("the caller has gone")) } else { Ok(()) }
}

fn each(names: Vec<Vec<u8>>, stop: Stop, f: impl Fn(Vec<u8>) -> Result<Vec<Event>> + Sync) -> Result<Vec<Event>> {
    let parts: Result<Vec<Vec<Event>>> = names.into_par_iter().map(|name| go_on(stop).and_then(|()| f(name))).collect();
    let parts = parts?;
    let mut all = Vec::with_capacity(parts.iter().map(Vec::len).sum());
    parts.into_iter().for_each(|p| all.extend(p));
    Ok(all)
}

/// Walks one directory of the upper layer. `lower` are the directories below it.
fn walk(dir: &Path, rel: &[u8], lower: &[PathBuf], stop: Stop) -> Result<Vec<Event>> {
    each(sys::read_dir_names(dir)?, stop, |name| {
        let full = dir.join(os(&name));
        let stat = lstat(&full)?;
        let path = join(rel, &name);
        let base = if lower.is_empty() { None } else { lookup(lower, &name)? };
        if stat.is_whiteout() {
            return Ok(base.map(|b| deleted(path, b.stat)).into_iter().collect());
        }
        let attrs = sys::llistxattr(&full)?;
        plain(&full, &attrs)?;
        let mut out = Vec::new();
        let skip = match &base {
            Some(b) => same(b, &stat, &full)?,
            None => false,
        };
        if !skip {
            out.push(event(path.clone(), stat, &full, &attrs)?);
        }
        if stat.is_dir() {
            out.extend(match base {
                Some(b) if is_opaque(&full, &attrs)? => replaced(&full, &path, &b.dirs, stop)?,
                Some(b) if !b.stat.is_dir() => {
                    return Err(unsupported("directory over a file without an opaque mark"));
                }
                Some(b) => walk(&full, &path, &b.dirs, stop)?,
                None => walk(&full, &path, &[], stop)?,
            });
        }
        Ok(out)
    })
}

/// A directory that was removed and made again. Overlayfs hides the old one as
/// a whole, so both are compared name by name.
fn replaced(dir: &Path, rel: &[u8], lower: &[PathBuf], stop: Stop) -> Result<Vec<Event>> {
    let mut names = sys::read_dir_names(dir)?;
    for d in lower {
        names.extend(sys::read_dir_names(d)?);
    }
    names.sort_unstable();
    names.dedup();
    each(names, stop, |name| {
        let full = dir.join(os(&name));
        let path = join(rel, &name);
        let base = lookup(lower, &name)?;
        let Some(stat) = lstat_opt(&full)?.filter(|s| !s.is_whiteout()) else {
            return Ok(base.map(|b| deleted(path, b.stat)).into_iter().collect());
        };
        let attrs = sys::llistxattr(&full)?;
        plain(&full, &attrs)?;
        let mut out = Vec::new();
        match &base {
            Some(b) if same(b, &stat, &full)? => {
                if !stat.is_dir() && stat.nlink > 1 {
                    let e = event(path.clone(), stat, &full, &attrs)?;
                    out.push(Event { kind: Kind::Linked, ..e });
                }
            }
            _ => out.push(event(path.clone(), stat, &full, &attrs)?),
        }
        if stat.is_dir() {
            out.extend(match base {
                Some(b) if b.stat.is_dir() => replaced(&full, &path, &b.dirs, stop)?,
                _ => walk(&full, &path, &[], stop)?,
            });
        }
        Ok(out)
    })
}

/// A header and the file whose contents follow it.
pub struct Entry {
    pub offset: u64,
    pub header: Vec<u8>,
    pub file: Option<(PathBuf, u64)>,
}

/// The whole tar stream, laid out but not yet read.
pub struct Plan {
    pub entries: Vec<Entry>,
    pub size: u64,
}

struct Writer<'a> {
    upper: &'a Path,
    latest: Option<i64>,
    plan: Plan,
    /// The first name of each hard-linked file, by inode.
    first: HashMap<u64, Vec<u8>>,
    /// Unchanged names of a hard-linked file that has not been written yet.
    waiting: HashMap<u64, Vec<Vec<u8>>>,
    dirs: HashSet<Vec<u8>>,
}

impl Writer<'_> {
    fn put(&mut self, h: Header, file: Option<PathBuf>) -> Result<()> {
        self.parents(h.name, h.kind == b'5')?;
        let mut header = Vec::with_capacity(BLOCK);
        h.write(&mut header).ok_or_else(|| unsupported("values that do not fit a tar header"))?;
        let file = file.filter(|_| h.size > 0).map(|f| (f, h.size));
        let offset = self.plan.size;
        let data = file.as_ref().map_or(0, |f| f.1);
        self.plan.size += header.len() as u64 + data.next_multiple_of(BLOCK as u64);
        self.plan.entries.push(Entry { offset, header, file });
        Ok(())
    }

    /// Writes the directories above `name` that are not in the tar yet.
    fn parents(&mut self, name: &[u8], is_dir: bool) -> Result<()> {
        let name = name.strip_suffix(b"/").unwrap_or(name);
        if let Some(i) = name.iter().rposition(|c| *c == b'/') {
            let parent = &name[..i];
            if !self.dirs.contains(parent) {
                self.dirs.insert(parent.to_vec());
                let full = self.upper.join(os(parent));
                let stat = lstat(&full)?;
                let attrs = sys::llistxattr(&full)?;
                self.add(event(parent.to_vec(), stat, &full, &attrs)?)?;
            }
        }
        if is_dir {
            self.dirs.insert(name.to_vec());
        }
        Ok(())
    }

    fn add(&mut self, e: Event) -> Result<()> {
        if e.kind == Kind::Deleted {
            let cut = e.path.iter().rposition(|c| *c == b'/').map_or(0, |i| i + 1);
            let name = [&e.path[..cut], b".wh.", &e.path[cut..]].concat();
            let h = Header {
                name: &name,
                link: b"",
                kind: b'0',
                mode: 0,
                uid: 0,
                gid: 0,
                size: 0,
                mtime: 0,
                dev: (0, 0),
                capability: None,
            };
            return self.put(h, None);
        }
        let s = &e.stat;
        let mut name = e.path.clone();
        let kind = match s.kind() {
            libc::S_IFREG => b'0',
            libc::S_IFLNK => b'2',
            libc::S_IFCHR => b'3',
            libc::S_IFBLK => b'4',
            libc::S_IFDIR => {
                name.push(b'/');
                b'5'
            }
            libc::S_IFIFO => b'6',
            _ => return Ok(()), // sockets are left out
        };
        let dev = if matches!(kind, b'3' | b'4') {
            (libc::major(s.rdev as _) as u32, libc::minor(s.rdev as _) as u32)
        } else {
            (0, 0)
        };
        let mut h = Header {
            name: &name,
            link: &e.link,
            kind,
            mode: s.mode & 0o7777,
            uid: s.uid,
            gid: s.gid,
            size: if kind == b'0' { s.size } else { 0 },
            mtime: self.latest.map_or(s.mtime.0, |l| s.mtime.0.min(l)),
            dev,
            capability: e.capability.as_deref(),
        };
        let mut later = Vec::new();
        if kind != b'5' && s.nlink > 1 {
            if let Some(first) = self.first.get(&s.ino).cloned() {
                h.kind = b'1';
                h.link = &first;
                h.size = 0;
                return self.put(h, None);
            }
            if e.kind == Kind::Linked {
                self.waiting.entry(s.ino).or_default().push(name);
                return Ok(());
            }
            self.first.insert(s.ino, name.clone());
            later = self.waiting.remove(&s.ino).unwrap_or_default();
        }
        let file = (kind == b'0').then(|| self.upper.join(os(&e.path)));
        self.put(Header { ..h }, file)?;
        for extra in later {
            self.put(Header { name: &extra, link: &name, kind: b'1', size: 0, ..h }, None)?;
        }
        Ok(())
    }
}

/// Lays out the tar of what `upper` changes. `lower` lists the layers below it,
/// topmost first. `latest` caps modification times.
pub fn plan(upper: &Path, lower: &[PathBuf], latest: Option<i64>, stop: Stop) -> Result<Plan> {
    let events = walk(upper, b"", lower, stop)?;
    let mut w = Writer {
        upper,
        latest,
        plan: Plan { entries: Vec::with_capacity(events.len() + 1), size: 0 },
        first: HashMap::new(),
        waiting: HashMap::new(),
        dirs: HashSet::new(),
    };
    for e in events {
        w.add(e)?;
    }
    let mut p = w.plan;
    p.entries.push(Entry { offset: p.size, header: vec![0; 2 * BLOCK], file: None });
    p.size += 2 * BLOCK as u64;
    Ok(p)
}
