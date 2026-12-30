//! Turns a planned tar into a gzip or plain layer blob.
use crate::changes::{Plan, unsupported};
use crate::gzip;
use crate::ordered;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;
use std::sync::mpsc;

pub const CHUNK: usize = 1 << 20;

fn open(p: &Path) -> Result<File> {
    std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW).open(p)
}

/// The tar bytes from `start` up to `start + CHUNK`.
fn read(plan: &Plan, start: u64) -> Result<Vec<u8>> {
    let end = (start + CHUNK as u64).min(plan.size);
    let mut buf = vec![0u8; (end - start) as usize];
    let first = plan.entries.partition_point(|e| e.offset <= start) - 1;
    for e in &plan.entries[first..] {
        if e.offset >= end {
            break;
        }
        let body = e.offset + e.header.len() as u64;
        if body > start {
            let from = start.max(e.offset);
            let to = end.min(body);
            buf[(from - start) as usize..(to - start) as usize]
                .copy_from_slice(&e.header[(from - e.offset) as usize..(to - e.offset) as usize]);
        }
        if let Some((path, size)) = &e.file {
            let from = start.max(body);
            let to = end.min(body + size);
            if from < to {
                let part = &mut buf[(from - start) as usize..(to - start) as usize];
                open(path)?.read_exact_at(part, from - body).map_err(|err| {
                    if err.kind() == ErrorKind::UnexpectedEof {
                        unsupported(format!("{} shrank while it was read", path.display()))
                    } else {
                        err
                    }
                })?;
            }
        }
    }
    Ok(buf)
}

pub fn hex(d: impl AsRef<[u8]>) -> String {
    d.as_ref().iter().fold(String::from("sha256:"), |s, b| s + &format!("{b:02x}"))
}

/// Sends the blob to `out` piece by piece and returns the digest of the tar.
pub fn pack(plan: &Plan, gz: bool, mut out: impl FnMut(Vec<u8>) -> Result<()>) -> Result<String> {
    let count = plan.size.div_ceil(CHUNK as u64) as usize;
    // Zeros are read and compressed faster than they are hashed, so the queue
    // needs a limit or it holds the layer. 16 pieces are about 8 ms of hashing.
    let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(16);
    std::thread::scope(|s| {
        let hasher = s.spawn(move || {
            let mut h = Sha256::new();
            rx.iter().for_each(|c| h.update(&c));
            hex(h.finalize())
        });
        let mut index = gzip::Index::default();
        if gz {
            out(gzip::HEADER.to_vec())?;
            ordered::run(
                count,
                gzip::Deflater::new,
                |z, i| {
                    let raw = read(plan, i as u64 * CHUNK as u64)?;
                    let small = z.chunk(&raw, i + 1 == count)?;
                    Ok((crc32fast::hash(&raw), raw, small))
                },
                |(crc, raw, small)| {
                    index.add(crc, raw.len(), small.len());
                    tx.send(raw).map_err(|_| Error::other("hashing stopped"))?;
                    out(small)
                },
            )?;
            out(index.finish())?;
        } else {
            ordered::run(
                count,
                || (),
                |(), i| read(plan, i as u64 * CHUNK as u64),
                |raw| {
                    tx.send(raw.clone()).map_err(|_| Error::other("hashing stopped"))?;
                    out(raw)
                },
            )?;
        }
        drop(tx);
        hasher.join().map_err(|_| Error::other("hashing failed"))
    })
}
