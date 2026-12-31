//! Packs and unpacks container image layers for containerd and Docker.
mod changes;
mod dense;
mod entry;
mod front;
mod gzip;
mod header;
mod inflate;
mod ordered;
mod pack;
mod service;
mod sys;
mod unpack;

use std::error::Error;
use std::fs::File;
use std::io::Write;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use tokio::runtime::Builder;
use unpack::{Format, Whiteouts};

#[global_allocator]
static ALLOC: mimalloc::MiMalloc = mimalloc::MiMalloc;

const USAGE: &str = "layerfast serve [--socket PATH] [--containerd PATH] [--content DIR]
layerfast diff UPPER [LOWER...] [--gzip]      write a layer to stdout, lowers topmost first
layerfast apply DIR [LOWER...] [--bottom]     unpack a layer from stdin into an empty DIR
layerfast --version";

fn raise_file_limit() {
    unsafe {
        let mut l: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut l) == 0 {
            l.rlim_cur = l.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &l);
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    raise_file_limit();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let option = |name: &str, default: &str| -> PathBuf {
        let at = args.iter().position(|a| a == name);
        at.and_then(|i| args.get(i + 1)).map_or(default, |v| v).into()
    };
    let flag = |name: &str| args.iter().any(|a| a == name);
    let paths: Vec<PathBuf> = args.iter().skip(1).filter(|a| !a.starts_with("--")).map(PathBuf::from).collect();
    match args.first().map(String::as_str) {
        Some(mode @ ("serve" | "work")) => {
            let config = service::Config {
                socket: option("--socket", "/run/layerfast/layerfast.sock"),
                containerd: option("--containerd", "/run/containerd/containerd.sock"),
                content: option("--content", "/var/lib/containerd/io.containerd.content.v1.content"),
            };
            if mode == "serve" {
                return Builder::new_current_thread().enable_all().build()?.block_on(front::serve(config));
            }
            // The async side only passes messages on. Every thread here keeps freed memory, so have few.
            let mut runtime = Builder::new_multi_thread();
            runtime.worker_threads(2).enable_all().on_thread_park(service::parked);
            runtime.build()?.block_on(service::work(config))
        }
        Some("diff") if !paths.is_empty() => {
            let plan = changes::plan(&paths[0], &paths[1..], None, &|| false)?;
            let mut out = std::io::stdout().lock();
            let digest = pack::pack(&plan, flag("--gzip"), |b| out.write_all(&b))?;
            eprintln!("{digest}");
            Ok(())
        }
        Some("apply") if !paths.is_empty() => {
            let blob = sys::slurp(&mut File::from(std::io::stdin().as_fd().try_clone_to_owned()?))?;
            let format = match &blob[..] {
                [0x1f, 0x8b, ..] => Format::Gzip,
                [0x28, 0xb5, 0x2f, 0xfd, ..] => Format::Zstd,
                _ => Format::Plain,
            };
            let whiteouts = if flag("--bottom") { Whiteouts::None } else { Whiteouts::Overlay };
            let root: &Path = &paths[0];
            let u = unpack::unpack(&blob, format, root, &paths[1..], whiteouts, false, &|| false)?;
            eprintln!("{} {}", u.digest, u.size);
            Ok(())
        }
        Some("--version") => {
            println!("layerfast {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2)
        }
    }
}
