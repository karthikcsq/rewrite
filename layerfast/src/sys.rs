//! The few Linux calls this needs that `std` does not offer.
use std::ffi::{CString, OsStr};
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub fn cstr(s: &[u8]) -> Result<CString> {
    CString::new(s).map_err(|_| Error::new(ErrorKind::InvalidInput, "path contains NUL"))
}

fn cpath(p: &Path) -> Result<CString> {
    cstr(p.as_os_str().as_bytes())
}

pub fn check(r: libc::c_int) -> Result<libc::c_int> {
    if r < 0 { Err(Error::last_os_error()) } else { Ok(r) }
}

#[derive(Clone, Copy)]
pub struct Stat {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub rdev: u64,
    pub ino: u64,
    pub nlink: u64,
    pub atime: (i64, i64),
    pub mtime: (i64, i64),
}

impl From<libc::stat> for Stat {
    #[allow(clippy::unnecessary_cast)] // field types differ between architectures
    fn from(s: libc::stat) -> Self {
        Stat {
            mode: s.st_mode,
            uid: s.st_uid,
            gid: s.st_gid,
            size: s.st_size as u64,
            rdev: s.st_rdev as u64,
            ino: s.st_ino as u64,
            nlink: s.st_nlink as u64,
            atime: (s.st_atime as i64, s.st_atime_nsec as i64),
            mtime: (s.st_mtime as i64, s.st_mtime_nsec as i64),
        }
    }
}

impl Stat {
    pub fn kind(&self) -> u32 {
        self.mode & libc::S_IFMT
    }
    pub fn is_dir(&self) -> bool {
        self.kind() == libc::S_IFDIR
    }
    pub fn is_link(&self) -> bool {
        self.kind() == libc::S_IFLNK
    }
    /// Overlayfs marks a deleted file with a character device numbered 0:0.
    pub fn is_whiteout(&self) -> bool {
        self.kind() == libc::S_IFCHR && self.rdev == 0
    }
}

pub fn lstat(p: &Path) -> Result<Stat> {
    let c = cpath(p)?;
    let mut s = unsafe { std::mem::zeroed() };
    check(unsafe { libc::lstat(c.as_ptr(), &mut s) })?;
    Ok(Stat::from(s))
}

pub fn fstat(fd: &impl AsRawFd) -> Result<Stat> {
    let mut s = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstat(fd.as_raw_fd(), &mut s) })?;
    Ok(Stat::from(s))
}

/// Like `lstat`, but a missing file is `None`.
pub fn lstat_opt(p: &Path) -> Result<Option<Stat>> {
    match lstat(p) {
        Ok(s) => Ok(Some(s)),
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// An extended attribute of `p` itself, not of what it links to.
pub fn lgetxattr(p: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let (c, n) = (cpath(p)?, cstr(name.as_bytes())?);
    let mut buf = vec![0u8; 256];
    loop {
        let r = unsafe { libc::lgetxattr(c.as_ptr(), n.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if r >= 0 {
            buf.truncate(r as usize);
            return Ok(Some(buf));
        }
        let e = Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ERANGE) if buf.len() < 1 << 17 => buf.resize(1 << 17, 0),
            Some(libc::ENODATA | libc::ENOTSUP) => return Ok(None),
            _ => return Err(e),
        }
    }
}

/// The names of all extended attributes of `p` itself.
pub fn llistxattr(p: &Path) -> Result<Vec<Vec<u8>>> {
    let c = cpath(p)?;
    let mut buf = vec![0u8; 512];
    loop {
        let r = unsafe { libc::llistxattr(c.as_ptr(), buf.as_mut_ptr().cast(), buf.len()) };
        if r >= 0 {
            buf.truncate(r as usize);
            return Ok(buf.split(|b| *b == 0).filter(|s| !s.is_empty()).map(<[u8]>::to_vec).collect());
        }
        let e = Error::last_os_error();
        match e.raw_os_error() {
            Some(libc::ERANGE) if buf.len() < 1 << 17 => buf.resize(1 << 17, 0),
            Some(libc::ENOTSUP) => return Ok(Vec::new()),
            _ => return Err(e),
        }
    }
}

/// Opens a directory below `root`. Symlinks resolve as if `root` were `/`, so
/// an archive cannot lead a write outside it.
pub fn open_dir_in_root(root: RawFd, path: &[u8]) -> Result<OwnedFd> {
    let c = cstr(if path.is_empty() { b"." } else { path })?;
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_IN_ROOT;
    let r = unsafe { libc::syscall(libc::SYS_openat2, root, c.as_ptr(), &how, size_of::<libc::open_how>()) };
    check(r as libc::c_int)?;
    Ok(unsafe { OwnedFd::from_raw_fd(r as RawFd) })
}

pub fn openat(dir: RawFd, name: &CString, flags: libc::c_int, mode: u32) -> Result<OwnedFd> {
    let fd = check(unsafe { libc::openat(dir, name.as_ptr(), flags | libc::O_CLOEXEC, mode) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn times(atime: (i64, i64), mtime: (i64, i64)) -> [libc::timespec; 2] {
    [atime, mtime].map(|(s, n)| {
        let mut t: libc::timespec = unsafe { std::mem::zeroed() };
        t.tv_sec = s as _;
        t.tv_nsec = n as _;
        t
    })
}

pub fn read_dir_names(p: &Path) -> Result<Vec<Vec<u8>>> {
    let mut names = Vec::new();
    for e in std::fs::read_dir(p)? {
        names.push(e?.file_name().as_bytes().to_vec());
    }
    names.sort_unstable();
    Ok(names)
}

pub fn os(b: &[u8]) -> &OsStr {
    OsStr::from_bytes(b)
}

/// A file mapped into memory.
pub struct Mapped(*const u8, usize);
unsafe impl Send for Mapped {}
unsafe impl Sync for Mapped {}

impl Mapped {
    /// The file must not change while it is mapped.
    pub fn new(f: &File) -> Result<Mapped> {
        let len = f.metadata()?.len() as usize;
        if len == 0 {
            return Ok(Mapped(std::ptr::NonNull::dangling().as_ptr(), 0)); // mmap refuses these
        }
        let at = unsafe { libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_PRIVATE, f.as_raw_fd(), 0) };
        if at == libc::MAP_FAILED { Err(Error::last_os_error()) } else { Ok(Mapped(at.cast(), len)) }
    }
}

impl std::ops::Deref for Mapped {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.0, self.1) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        if self.1 > 0 {
            unsafe { libc::munmap(self.0.cast_mut().cast(), self.1) };
        }
    }
}

/// Everything `f` has left to read, copied by the kernel. Reading that into a
/// growing buffer moves large input many times.
pub fn slurp(f: &mut File) -> Result<Mapped> {
    let mut m =
        File::from(unsafe { OwnedFd::from_raw_fd(check(libc::memfd_create(c"blob".as_ptr(), libc::MFD_CLOEXEC))?) });
    std::io::copy(f, &mut m)?;
    Mapped::new(&m)
}
