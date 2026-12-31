//! Unpacks a layer into an empty snapshot directory.
//!
//! One thread reads the tar and makes directories and links. Others write the
//! files. The result is what containerd's `archive.Apply` leaves.
use crate::changes::{Stop, go_on, unsupported};
use crate::entry::{Entry, Input, Slice, next};
use crate::gzip::{self, Inflater};
use crate::pack::{CHUNK, hex};
use crate::sys::{self, check, cstr, openat, times};
use crate::{inflate, ordered};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{Error, Read, Result};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Format {
    Plain,
    Gzip,
    Zstd,
}

/// How whiteouts are stored.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Whiteouts {
    /// As overlayfs reads them.
    Overlay,
    /// The bottom layer has nothing to delete, so there should be none.
    None,
}

pub struct Unpacked {
    pub digest: String,
    pub size: u64,
}

type Piece = Result<Arc<Vec<u8>>>;

/// Decompresses `blob` and sends it on in pieces.
fn decompress(blob: &[u8], format: Format, tx: &SyncSender<Piece>) -> Result<()> {
    let send = |p: Vec<u8>| tx.send(Ok(Arc::new(p))).map_err(|_| Error::other("unpacking stopped"));
    let stream = |mut r: Box<dyn Read + '_>| loop {
        let mut p = Vec::with_capacity(CHUNK);
        if (&mut r).take(CHUNK as u64).read_to_end(&mut p)? == 0 {
            return Ok(());
        }
        send(p)?;
    };
    match format {
        Format::Plain => ordered::run(
            blob.len().div_ceil(CHUNK),
            || (),
            |(), i| Ok(blob[i * CHUNK..blob.len().min((i + 1) * CHUNK)].to_vec()),
            send,
        ),
        Format::Zstd => stream(Box::new(zstd::Decoder::with_buffer(blob)?)),
        Format::Gzip => {
            let Some(p) = gzip::pieces(blob) else {
                if blob.len() >= 4 * inflate::PIECE && ordered::threads() >= 4 {
                    return inflate::gunzip(blob, inflate::PIECE, send);
                }
                return stream(Box::new(flate2::bufread::MultiGzDecoder::new(blob)));
            };
            let mut crc = crc32fast::Hasher::new();
            ordered::run(
                p.ranges.len(),
                Inflater::new,
                |z, i| {
                    let last = i + 1 == p.ranges.len();
                    let raw = z.chunk(&blob[p.ranges[i].clone()], p.raw_len(i), last)?;
                    let mut c = crc32fast::Hasher::new();
                    c.update(&raw);
                    Ok((raw, c))
                },
                |(raw, c)| {
                    crc.combine(&c);
                    send(raw)
                },
            )?;
            if crc.finalize() != p.crc {
                return Err(Error::other("gzip: wrong checksum"));
            }
            Ok(())
        }
    }
}

struct Meta {
    mode: u32,
    uid: u32,
    gid: u32,
    atime: (i64, i64),
    mtime: (i64, i64),
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
}

fn set_xattr(path: &CString, (key, value): &(Vec<u8>, Vec<u8>), regular_or_dir: bool) -> Result<()> {
    if key.starts_with(b"trusted.") {
        return Ok(()); // containerd ignores these too
    }
    let k = cstr(key)?;
    let r = unsafe { libc::lsetxattr(path.as_ptr(), k.as_ptr(), value.as_ptr().cast(), value.len(), 0) };
    check(r).map(drop).or_else(|e| match e.raw_os_error() {
        Some(libc::ENOTSUP) => Ok(()),
        Some(libc::EPERM) if key.starts_with(b"user.") && !regular_or_dir => Ok(()),
        _ => Err(e),
    })
}

fn proc_path(fd: RawFd, name: Option<&CString>) -> CString {
    let mut p = format!("/proc/self/fd/{fd}").into_bytes();
    if let Some(n) = name {
        p.push(b'/');
        p.extend_from_slice(n.as_bytes());
    }
    CString::new(p).unwrap()
}

impl Meta {
    fn of(e: &mut Entry) -> Meta {
        Meta {
            mode: e.mode & 0o7777,
            uid: e.uid,
            gid: e.gid,
            atime: e.atime,
            mtime: e.mtime,
            xattrs: std::mem::take(&mut e.xattrs),
        }
    }

    fn to_fd(&self, fd: &OwnedFd) -> Result<()> {
        let raw = fd.as_raw_fd();
        check(unsafe { libc::fchown(raw, self.uid, self.gid) })?;
        for x in &self.xattrs {
            if x.0.starts_with(b"trusted.") {
                continue;
            }
            let k = cstr(&x.0)?;
            let r = unsafe { libc::fsetxattr(raw, k.as_ptr(), x.1.as_ptr().cast(), x.1.len(), 0) };
            if let Err(e) = check(r)
                && e.raw_os_error() != Some(libc::ENOTSUP)
            {
                return Err(e);
            }
        }
        check(unsafe { libc::fchmod(raw, self.mode) })?;
        self.set_times(fd)
    }

    fn set_times(&self, fd: &OwnedFd) -> Result<()> {
        let t = times(self.atime, self.mtime);
        check(unsafe { libc::futimens(fd.as_raw_fd(), t.as_ptr()) }).map(drop)
    }

    /// For links and special files, which cannot simply be opened.
    fn to_name(&self, dir: RawFd, name: &CString, kind: u8) -> Result<()> {
        let flag = libc::AT_SYMLINK_NOFOLLOW;
        check(unsafe { libc::fchownat(dir, name.as_ptr(), self.uid, self.gid, flag) })?;
        if !self.xattrs.is_empty() {
            let p = proc_path(dir, Some(name));
            let regular = kind == b'0';
            self.xattrs.iter().try_for_each(|x| set_xattr(&p, x, regular))?;
        }
        if kind != b'2' {
            check(unsafe { libc::fchmodat(dir, name.as_ptr(), self.mode, 0) })?;
        }
        let t = times(self.atime, self.mtime);
        check(unsafe { libc::utimensat(dir, name.as_ptr(), t.as_ptr(), flag) }).map(drop)
    }
}

struct Dir {
    fd: OwnedFd,
    ino: u64,
}

/// A large file that several threads fill.
struct Shared {
    file: File,
    meta: Meta,
    parts: AtomicUsize,
}

enum Job {
    File { dir: Arc<Dir>, name: CString, meta: Meta, data: Vec<Slice> },
    Part { to: Arc<Shared>, at: u64, data: Slice },
    End(Arc<Shared>),
}

impl Shared {
    /// The last part to finish also sets owner, mode and times.
    fn release(this: Arc<Shared>) -> Result<()> {
        if this.parts.fetch_sub(1, Ordering::AcqRel) == 1 {
            let fd = OwnedFd::from(this.file.try_clone()?);
            this.meta.to_fd(&fd)?;
        }
        Ok(())
    }
}

const CREATE: libc::c_int = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;

impl Job {
    fn run(self) -> Result<()> {
        match self {
            Job::File { dir, name, meta, data } => {
                let f = File::from(openat(dir.fd.as_raw_fd(), &name, CREATE, 0o600)?);
                let mut at = 0;
                for (p, r) in data {
                    let n = r.len() as u64;
                    f.write_all_at(&p[r], at)?;
                    at += n;
                }
                meta.to_fd(&f.into())
            }
            Job::Part { to, at, data: (p, r) } => {
                to.file.write_all_at(&p[r], at)?;
                Shared::release(to)
            }
            Job::End(to) => Shared::release(to),
        }
    }
}

/// Counts unfinished jobs, so the reader can wait for them.
#[derive(Default)]
struct Pending {
    count: Mutex<usize>,
    zero: Condvar,
    failed: AtomicBool,
    error: Mutex<Option<Error>>,
}

impl Pending {
    fn finish(&self, r: Result<()>) {
        if let Err(e) = r {
            self.error.lock().unwrap().get_or_insert(e);
            self.failed.store(true, Ordering::Release);
        }
        let mut c = self.count.lock().unwrap();
        *c -= 1;
        if *c == 0 {
            self.zero.notify_all();
        }
    }

    fn wait(&self) -> Result<()> {
        let mut c = self.count.lock().unwrap();
        while *c > 0 {
            c = self.zero.wait(c).unwrap();
        }
        drop(c);
        self.error.lock().unwrap().take().map_or(Ok(()), Err)
    }
}

/// `path` without `.`, `..` and doubled slashes, as components.
fn clean(path: &[u8]) -> Result<Vec<&[u8]>> {
    let mut out = Vec::new();
    for c in path.split(|b| *b == b'/') {
        match c {
            b"" | b"." => {}
            b".." => return Err(unsupported("a path with ..")),
            _ if c.contains(&0) => return Err(unsupported("a path with a NUL")),
            c => out.push(c),
        }
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq)]
enum Made {
    Dir,
    Other,
}

/// A hard link, made once its target is written.
struct Link {
    entry: Entry,
    from: Arc<Dir>,
    target: CString,
    dir: Arc<Dir>,
    name: CString,
}

struct Tree<'a> {
    root: Arc<Dir>,
    parents: &'a [PathBuf],
    whiteouts: Whiteouts,
    /// Directories by path. A path never changes its meaning, because replacing
    /// a directory or a link in the same layer is left to containerd.
    dirs: HashMap<Vec<u8>, Arc<Dir>>,
    /// Everything made so far, by directory inode and name.
    made: HashMap<(u64, Vec<u8>), Made>,
    links: Vec<Link>,
    dir_times: Vec<(Vec<u8>, Meta)>,
    jobs: queue::Sender,
    pending: &'a Pending,
}

/// A bounded queue that many threads read from.
mod queue {
    use super::{Job, Receiver, SyncSender};
    use std::sync::Mutex;
    pub type Sender = SyncSender<Vec<Job>>;
    pub type Queue = Mutex<Receiver<Vec<Job>>>;
}

impl Tree<'_> {
    fn open(&self, path: &[u8]) -> Result<Arc<Dir>> {
        let fd = sys::open_dir_in_root(self.root.fd.as_raw_fd(), path)?;
        let ino = sys::fstat(&fd)?.ino;
        Ok(Arc::new(Dir { fd, ino }))
    }

    /// Opens a directory of the layer, making it if the layer did not list it.
    fn dir(&mut self, parts: &[&[u8]]) -> Result<Arc<Dir>> {
        if parts.is_empty() {
            return Ok(self.root.clone());
        }
        let path = parts.join(&b'/');
        if let Some(d) = self.dirs.get(&path) {
            return Ok(d.clone());
        }
        let d = match self.open(&path) {
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => {
                self.flush()?;
                let up = self.dir(&parts[..parts.len() - 1])?;
                let last = parts[parts.len() - 1];
                if self.made.contains_key(&(up.ino, last.to_vec())) {
                    return Err(unsupported("a dangling link used as a directory"));
                }
                let name = cstr(last)?;
                check(unsafe { libc::mkdirat(up.fd.as_raw_fd(), name.as_ptr(), 0o755) })?;
                check(unsafe { libc::fchmodat(up.fd.as_raw_fd(), name.as_ptr(), 0o755, 0) })?;
                self.made.insert((up.ino, last.to_vec()), Made::Dir);
                let d = self.open(&path)?;
                self.inherit(&path, &d)?;
                d
            }
            r => r?,
        };
        self.remember(path, &d);
        Ok(d)
    }

    fn remember(&mut self, path: Vec<u8>, d: &Arc<Dir>) {
        if self.dirs.len() >= 4096 {
            self.dirs.clear(); // open files are limited
        }
        self.dirs.insert(path, d.clone());
    }

    /// An unlisted directory looks like the one in the layers below.
    fn inherit(&self, path: &[u8], d: &Dir) -> Result<()> {
        for p in self.parents {
            let root = File::open(p)?;
            let from = match sys::open_dir_in_root(root.as_raw_fd(), path) {
                Ok(f) => f,
                Err(e) if e.raw_os_error() == Some(libc::ENOENT) => continue,
                Err(e) if e.raw_os_error() == Some(libc::ENOTDIR) => return Err(unsupported("a replaced parent")),
                Err(e) => return Err(e),
            };
            let s = sys::fstat(&from)?;
            let p = PathBuf::from(sys::os(proc_path(from.as_raw_fd(), None).as_bytes()));
            // Through /proc this names the link, so list what it points at.
            let real = std::fs::read_link(&p)?;
            let mut xattrs = Vec::new();
            for k in sys::llistxattr(&real)? {
                if !k.starts_with(b"trusted.") {
                    let v = sys::lgetxattr(&real, std::str::from_utf8(&k).map_err(Error::other)?)?;
                    xattrs.extend(v.map(|v| (k, v)));
                }
            }
            return Meta { mode: s.mode & 0o7777, uid: s.uid, gid: s.gid, atime: s.atime, mtime: s.mtime, xattrs }
                .to_fd(&d.fd);
        }
        Ok(())
    }

    /// Finishes everything started so far.
    fn flush(&mut self) -> Result<()> {
        self.pending.wait()?;
        for Link { mut entry, from, target, dir, name } in std::mem::take(&mut self.links) {
            let to = dir.fd.as_raw_fd();
            check(unsafe { libc::linkat(from.fd.as_raw_fd(), target.as_ptr(), to, name.as_ptr(), 0) })?;
            // containerd sets owner, mode and times again through the new name.
            let mut s: libc::stat = unsafe { std::mem::zeroed() };
            check(unsafe { libc::fstatat(to, name.as_ptr(), &mut s, libc::AT_SYMLINK_NOFOLLOW) })?;
            let kind = match s.st_mode & libc::S_IFMT {
                libc::S_IFLNK => return Err(unsupported("a hard link to a link")),
                libc::S_IFREG => b'0',
                _ => b'3',
            };
            Meta::of(&mut entry).to_name(to, &name, kind)?;
        }
        Ok(())
    }

    fn send(&self, batch: Vec<Job>) -> Result<()> {
        *self.pending.count.lock().unwrap() += 1;
        self.jobs.send(batch).map_err(|_| Error::other("writers stopped"))
    }

    /// Makes one entry. `batch` collects small files.
    fn add<I: Iterator<Item = Piece>>(
        &mut self,
        mut e: Entry,
        input: &mut Input<I>,
        batch: &mut Vec<Job>,
    ) -> Result<()> {
        let path = e.name.clone();
        let parts = clean(&path)?;
        let Some((last, up)) = parts.split_last() else {
            return input.skip(e.size.next_multiple_of(512)); // the root itself
        };
        let dir = self.dir(up)?;
        let at = dir.fd.as_raw_fd();

        if let Some(hidden) = last.strip_prefix(b".wh.") {
            if self.whiteouts == Whiteouts::None {
                return Err(unsupported("a whiteout in the bottom layer"));
            }
            if *last == b".wh..wh..opq" {
                let (k, v) = (c"trusted.overlay.opaque", b"y");
                check(unsafe { libc::fsetxattr(at, k.as_ptr(), v.as_ptr().cast(), 1, 0) })?;
            } else {
                if matches!(hidden, b"" | b"." | b"..")
                    || self.made.insert((dir.ino, hidden.to_vec()), Made::Other).is_some()
                {
                    return Err(unsupported("a whiteout of a file in the same layer"));
                }
                let n = cstr(hidden)?;
                check(unsafe { libc::mknodat(at, n.as_ptr(), libc::S_IFCHR, 0) })?;
                check(unsafe { libc::fchownat(at, n.as_ptr(), e.uid, e.gid, 0) })?;
            }
            return input.skip(e.size.next_multiple_of(512));
        }

        let name = cstr(last)?;
        let kind = if e.kind == b'5' { Made::Dir } else { Made::Other };
        match (self.made.insert((dir.ino, last.to_vec()), kind), kind) {
            (None, Made::Dir) => {
                check(unsafe { libc::mkdirat(at, name.as_ptr(), 0o700) })?;
            }
            (None, _) | (Some(Made::Dir), Made::Dir) => {}
            (Some(Made::Other), Made::Other) => {
                self.send(std::mem::take(batch))?;
                self.flush()?;
                // Replacing a link would change what cached paths mean.
                let old = openat(at, &name, libc::O_PATH | libc::O_NOFOLLOW, 0)?;
                if sys::fstat(&old)?.kind() != libc::S_IFREG {
                    return Err(unsupported("an entry that replaces a link or device"));
                }
                check(unsafe { libc::unlinkat(at, name.as_ptr(), 0) })?;
            }
            _ => return Err(unsupported("a file and a directory of the same name")),
        }
        let pad = e.size.next_multiple_of(512) - e.size;
        match e.kind {
            b'0' => {
                let size = e.size;
                let mut meta = Some(Meta::of(&mut e));
                let mut data = Vec::new();
                let mut shared: Option<Arc<Shared>> = None;
                let mut done = 0;
                while done < size {
                    let part = input.slice(size - done)?;
                    let n = part.1.len() as u64;
                    if size <= CHUNK as u64 {
                        data.push(part);
                    } else {
                        let to = match &shared {
                            Some(s) => s.clone(),
                            None => {
                                let file = File::from(openat(at, &name, CREATE, 0o600)?);
                                let parts = AtomicUsize::new(1);
                                shared.insert(Arc::new(Shared { file, meta: meta.take().unwrap(), parts })).clone()
                            }
                        };
                        to.parts.fetch_add(1, Ordering::Relaxed);
                        self.send(vec![Job::Part { to, at: done, data: part }])?;
                    }
                    done += n;
                }
                match shared {
                    Some(s) => self.send(vec![Job::End(s)])?,
                    None => batch.push(Job::File { dir, name, meta: meta.unwrap(), data }),
                }
            }
            b'5' => {
                let path = parts.join(&b'/');
                let d = match self.dirs.get(&path) {
                    Some(d) => d.clone(),
                    None => self.open(&path)?,
                };
                self.remember(path.clone(), &d);
                let meta = Meta::of(&mut e);
                meta.to_fd(&d.fd)?;
                self.dir_times.push((path, meta));
            }
            b'1' => {
                let link = std::mem::take(&mut e.link);
                let target = clean(&link)?;
                let Some((last, up)) = target.split_last() else {
                    return Err(unsupported("a hard link to the root"));
                };
                let from = match self.dirs.get(&up.join(&b'/')) {
                    Some(d) => d.clone(),
                    None => self.open(&up.join(&b'/'))?,
                };
                if self.made.get(&(from.ino, last.to_vec())) != Some(&Made::Other) {
                    return Err(unsupported("a hard link before its target"));
                }
                self.links.push(Link { entry: e, from, target: cstr(last)?, dir, name });
            }
            b'2' => {
                let target = cstr(&e.link)?;
                check(unsafe { libc::symlinkat(target.as_ptr(), at, name.as_ptr()) })?;
                Meta::of(&mut e).to_name(at, &name, b'2')?;
            }
            k => {
                let kind = match k {
                    b'3' => libc::S_IFCHR,
                    b'4' => libc::S_IFBLK,
                    _ => libc::S_IFIFO,
                };
                let dev = libc::makedev(e.dev.0, e.dev.1);
                check(unsafe { libc::mknodat(at, name.as_ptr(), kind | (e.mode & 0o7777), dev) })?;
                Meta::of(&mut e).to_name(at, &name, k)?;
            }
        }
        input.skip(pad)
    }
}

fn extract(
    rx: Receiver<Piece>,
    root: OwnedFd,
    parents: &[PathBuf],
    whiteouts: Whiteouts,
    jobs: queue::Sender,
    pending: &Pending,
) -> Result<()> {
    let ino = sys::fstat(&root)?.ino;
    let mut tree = Tree {
        root: Arc::new(Dir { fd: root, ino }),
        parents,
        whiteouts,
        dirs: HashMap::new(),
        made: HashMap::new(),
        links: Vec::new(),
        dir_times: Vec::new(),
        jobs,
        pending,
    };
    let mut input = Input::new(rx.into_iter());
    let mut batch = Vec::new();
    let mut held = 0;
    while let Some(e) = next(&mut input)? {
        if pending.failed.load(Ordering::Acquire) {
            break;
        }
        held += e.size;
        // Links and unlisted parents need the files before them.
        if !batch.is_empty() && (batch.len() >= 32 || held >= CHUNK as u64 || e.kind != b'0') {
            tree.send(std::mem::take(&mut batch))?;
            held = e.size;
        }
        tree.add(e, &mut input, &mut batch)?;
    }
    if !batch.is_empty() {
        tree.send(batch)?;
    }
    tree.flush()?;
    for (path, meta) in std::mem::take(&mut tree.dir_times) {
        let d = match tree.dirs.get(&path) {
            Some(d) => d.clone(),
            None => tree.open(&path)?,
        };
        meta.set_times(&d.fd)?;
    }
    input.drain()
}

/// Empties a directory again after a failed attempt.
pub fn wipe(root: &Path) -> Result<()> {
    for e in std::fs::read_dir(root)? {
        let e = e?;
        if e.file_type()?.is_dir() {
            std::fs::remove_dir_all(e.path())?;
        } else {
            std::fs::remove_file(e.path())?;
        }
    }
    let p = cstr(std::os::unix::ffi::OsStrExt::as_bytes(root.as_os_str()))?;
    unsafe { libc::lremovexattr(p.as_ptr(), c"trusted.overlay.opaque".as_ptr()) };
    Ok(())
}

/// Unpacks `blob` into `root`, which must be empty. After an error it is empty
/// again.
pub fn unpack(
    blob: &[u8],
    format: Format,
    root: &Path,
    parents: &[PathBuf],
    whiteouts: Whiteouts,
    sync: bool,
    stop: Stop,
) -> Result<Unpacked> {
    if std::fs::read_dir(root)?.next().is_some() {
        return Err(unsupported("the target is not empty"));
    }
    let fd = OwnedFd::from(File::open(root)?);
    let pending = Pending::default();
    let writers = ordered::threads();
    let result = std::thread::scope(|s| {
        let (raw_tx, raw_rx) = sync_channel::<Piece>(4);
        let (hash_tx, hash_rx) = sync_channel::<Arc<Vec<u8>>>(16);
        let (tx, rx) = sync_channel::<Piece>(16);
        let (job_tx, job_rx) = sync_channel::<Vec<Job>>(writers * 2);
        s.spawn(move || {
            if let Err(e) = decompress(blob, format, &raw_tx) {
                let _ = raw_tx.send(Err(e));
            }
        });
        // Every piece goes both to the hasher and to the reader.
        s.spawn(move || {
            for p in raw_rx {
                let p = go_on(stop).and(p);
                if let Ok(p) = &p {
                    let _ = hash_tx.send(p.clone());
                }
                if tx.send(p).is_err() {
                    return;
                }
            }
        });
        let hasher = s.spawn(move || {
            let (mut h, mut size) = (Sha256::new(), 0);
            for p in hash_rx {
                h.update(&*p);
                size += p.len() as u64;
            }
            Unpacked { digest: hex(h.finalize()), size }
        });
        let shared: Arc<queue::Queue> = Arc::new(Mutex::new(job_rx));
        for _ in 0..writers {
            let (queue, pending) = (shared.clone(), &pending);
            s.spawn(move || {
                loop {
                    let Ok(batch) = queue.lock().unwrap().recv() else { return };
                    pending.finish(batch.into_iter().try_for_each(Job::run));
                }
            });
        }
        drop(shared);
        let r = extract(rx, fd, parents, whiteouts, job_tx, &pending);
        let digest = hasher.join().map_err(|_| Error::other("hashing failed"));
        // A write error explains more than what followed from it.
        r.and(digest).map_err(|e| pending.error.lock().unwrap().take().unwrap_or(e))
    });
    let result = result.and_then(|u| {
        if sync {
            let f = File::open(root)?;
            check(unsafe { libc::syncfs(f.as_raw_fd()) })?;
        }
        Ok(u)
    });
    // Once the caller has gone, the directory may be in use again.
    if result.is_err() && !stop() {
        wipe(root)?;
    }
    result
}
