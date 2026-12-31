//! containerd's diff service, served by the worker process.
use crate::changes::{self, go_on, unsupported};
use crate::pack::pack;
use crate::sys::Mapped;
use crate::unpack::{Format, Whiteouts, unpack};
use content::content_client::ContentClient;
use content::{AbortRequest, Info, UpdateRequest, WriteAction, WriteContentRequest, WriteContentResponse};
use diff::diff_server::{Diff, DiffServer};
use diff::{ApplyRequest, ApplyResponse, DiffRequest, DiffResponse};
use leases::leases_client::LeasesClient;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Error, Result as IoResult};
use std::os::fd::AsFd;
use std::os::unix::net::UnixStream as StdStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UnixStream;
use tokio::runtime::Handle;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, watch};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tonic::{Code, Request, Response, Status, Streaming};
use types::{Descriptor, Mount};

#[allow(clippy::all)]
#[allow(dead_code)]
pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/proto.rs"));
}
use proto::containerd::services::{content::v1 as content, diff::v1 as diff, leases::v1 as leases};
use proto::containerd::types;

const UNCOMPRESSED: &str = "containerd.io/uncompressed";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";

/// How long an upload may go on after its caller has gone. Removing it takes
/// milliseconds. If containerd hangs, the end of the lease removes it instead.
const CLEANUP: Duration = Duration::from_secs(10);

pub struct Config {
    pub socket: PathBuf,
    pub containerd: PathBuf,
    pub content: PathBuf,
}

/// The directories of an overlay mount.
#[derive(Default, Debug, PartialEq)]
struct Overlay {
    upper: Option<PathBuf>,
    /// Topmost first.
    lower: Vec<PathBuf>,
}

fn overlay(m: &Mount) -> IoResult<Overlay> {
    let mut o = Overlay::default();
    for opt in &m.options {
        if let Some(u) = opt.strip_prefix("upperdir=") {
            o.upper = Some(u.into());
        } else if let Some(l) = opt.strip_prefix("lowerdir=") {
            if l.contains("::") || l.contains('\\') {
                return Err(unsupported("an escaped lowerdir"));
            }
            o.lower = l.split(':').map(PathBuf::from).collect();
        } else if !opt.starts_with("workdir=")
            && !matches!(&**opt, "rw" | "index=off" | "userxattr" | "volatile" | "redirect_dir=off")
        {
            return Err(unsupported(format!("overlay option {opt}")));
        }
    }
    Ok(o)
}

/// All layers of a mounted snapshot, topmost first.
fn layers(m: &Mount) -> IoResult<Vec<PathBuf>> {
    match m.r#type.as_str() {
        "bind" => Ok(vec![PathBuf::from(&m.source)]),
        "overlay" => {
            let o = overlay(m)?;
            Ok(o.upper.into_iter().chain(o.lower).collect())
        }
        t => Err(unsupported(format!("mount type {t}"))),
    }
}

/// The one directory that `right` has and `left` has not, and those below it.
fn changed(left: &[Mount], right: &[Mount]) -> IoResult<(PathBuf, Vec<PathBuf>)> {
    let (below, all) = match (left, right) {
        ([], [r]) if r.r#type == "bind" => (Vec::new(), layers(r)?),
        ([l], [r]) if r.r#type == "overlay" => (layers(l)?, layers(r)?),
        _ => return Err(unsupported("more than one mount")),
    };
    match all.split_first() {
        Some((top, rest)) if rest == below => Ok((top.clone(), below)),
        _ => Err(unsupported("snapshots more than one layer apart")),
    }
}

/// Where a layer is unpacked to, and the layers below it.
pub fn target(mounts: &[Mount]) -> IoResult<(PathBuf, Vec<PathBuf>, Whiteouts)> {
    let [m] = mounts else { return Err(unsupported("more than one mount")) };
    match m.r#type.as_str() {
        "bind" if m.options.iter().any(|o| o == "rw") => Ok((PathBuf::from(&m.source), Vec::new(), Whiteouts::None)),
        "overlay" => {
            let o = overlay(m)?;
            Ok((o.upper.ok_or_else(|| unsupported("a read-only target"))?, o.lower, Whiteouts::Overlay))
        }
        t => Err(unsupported(format!("mount type {t}"))),
    }
}

fn format_of(media: &str, blob: &[u8]) -> IoResult<Format> {
    let found = if blob.starts_with(&[0x1f, 0x8b, 8]) {
        Format::Gzip
    } else if blob.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        Format::Zstd
    } else {
        Format::Plain
    };
    let said = match media {
        "application/vnd.docker.image.rootfs.diff.tar" | "application/vnd.docker.image.rootfs.foreign.diff.tar" => {
            return Ok(found);
        }
        "application/vnd.docker.image.rootfs.diff.tar.gzip"
        | "application/vnd.docker.image.rootfs.foreign.diff.tar.gzip"
        | "application/vnd.oci.image.layer.v1.tar+gzip"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+gzip" => Format::Gzip,
        "application/vnd.docker.image.rootfs.diff.tar.zstd"
        | "application/vnd.oci.image.layer.v1.tar+zstd"
        | "application/vnd.oci.image.layer.nondistributable.v1.tar+zstd" => Format::Zstd,
        LAYER | "application/vnd.oci.image.layer.nondistributable.v1.tar" => Format::Plain,
        m => return Err(unsupported(format!("media type {m}"))),
    };
    if said == found { Ok(said) } else { Err(unsupported("contents that do not match the media type")) }
}

/// Gives the memory this thread has freed back to the system.
fn collect() {
    unsafe { libmimalloc_sys::mi_collect(true) };
}

/// Counts the requests being worked on.
struct Busy;
static BUSY: AtomicUsize = AtomicUsize::new(0);

impl Busy {
    fn new() -> Busy {
        BUSY.fetch_add(1, Ordering::Relaxed);
        Busy
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Called when an async thread has nothing to do. That happens all the time
/// during an upload, where collecting would slow it down.
pub fn parked() {
    if BUSY.load(Ordering::Relaxed) == 0 {
        collect();
    }
}

/// Runs `f` on its own thread and gives the memory it used back to the system.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> IoResult<T> + Send + 'static) -> Result<T, Status> {
    let r = tokio::task::spawn_blocking(|| {
        let r = f();
        rayon::broadcast(|_| collect());
        collect();
        r
    });
    match r.await {
        Ok(r) => Ok(r?),
        // What it left on the disk is unknown. The front cleans up once this process has ended.
        Err(_) => std::process::abort(),
    }
}

struct Service {
    config: Config,
    channel: Channel,
    refs: AtomicU64,
    /// Closes when the last upload is done.
    _alive: mpsc::Sender<()>,
}

/// "Not implemented" makes containerd use its own code, so every failure here
/// costs time and not correctness.
pub fn decline(what: &str, why: impl std::fmt::Display) -> Status {
    eprintln!("layerfast: {what} left to containerd: {why}");
    Status::unimplemented(why.to_string())
}

/// Tells whether a request still waits. The request holds the other end, and
/// tonic drops the request when the caller gives up.
#[derive(Clone)]
struct Caller(watch::Receiver<()>);

impl Caller {
    fn new() -> (watch::Sender<()>, Caller) {
        let (held, seen) = watch::channel(());
        (held, Caller(seen))
    }

    fn gone(&self) -> bool {
        self.0.has_changed().is_err()
    }

    /// Returns once the caller has gone.
    async fn left(&self) {
        while self.0.clone().changed().await.is_ok() {}
    }
}

fn seconds(t: Instant) -> f64 {
    t.elapsed().as_secs_f64()
}

impl Service {
    fn request<T>(&self, body: T, namespace: &str, lease: Option<&str>) -> Result<Request<T>, Status> {
        let mut r = Request::new(body);
        let bad = |_| Status::invalid_argument("namespace or lease");
        r.metadata_mut().insert("containerd-namespace", namespace.parse().map_err(bad)?);
        if let Some(l) = lease {
            r.metadata_mut().insert("containerd-lease", l.parse().map_err(bad)?);
        }
        Ok(r)
    }

    /// containerd does not pass on the caller's lease. Without one the new blob
    /// could be collected before the caller refers to it, so hold it a while.
    async fn lease(&self, namespace: &str, id: &str) -> Result<(), Status> {
        let until = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default() + Duration::from_secs(900);
        let labels = HashMap::from([("containerd.io/gc.expire".to_string(), rfc3339(until.as_secs()))]);
        let r = self.request(leases::CreateRequest { id: id.into(), labels }, namespace, None)?;
        LeasesClient::new(self.channel.clone()).create(r).await.map(drop)
    }

    /// The upload has a task of its own, so that it can still remove what it left
    /// in containerd when the caller has gone.
    async fn write(self: &Arc<Self>, r: DiffRequest, namespace: String) -> Result<Descriptor, Status> {
        let (_held, caller) = Caller::new();
        let service = self.clone();
        let task = tokio::spawn(async move {
            let id = format!("layerfast-{}", service.refs.fetch_add(1, Ordering::Relaxed));
            let work = async {
                let mut answers = None;
                let result = service.upload(r, &namespace, &id, caller.clone(), &mut answers).await;
                // A finished blob keeps its lease even if the caller has gone. containerd may
                // have told another caller that the blob exists, without adding it to that
                // caller's lease.
                if let Err(e) = &result {
                    if caller.gone() {
                        eprintln!("layerfast: packing stopped: {}", e.message());
                    }
                    // containerd lets go of the upload before it ends the answers. Removed any
                    // earlier, a part of it could stay for good.
                    if let Some(mut a) = answers {
                        while let Ok(Some(_)) = a.message().await {}
                    }
                    service.discard(&namespace, &id).await?;
                }
                result
            };
            let limit = async {
                caller.left().await;
                tokio::time::sleep(CLEANUP).await;
            };
            tokio::select! {
                result = work => result,
                () = limit => {
                    eprintln!("layerfast: containerd does not answer, {id} is left to its lease");
                    Err(Status::deadline_exceeded("containerd does not answer"))
                }
            }
        });
        task.await.map_err(|e| Status::internal(e.to_string()))?
    }

    /// Removes an upload that nobody will use, and its lease.
    async fn discard(&self, namespace: &str, id: &str) -> Result<(), Status> {
        let abort = self.request(AbortRequest { r#ref: id.into() }, namespace, None)?;
        let _ = ContentClient::new(self.channel.clone()).abort(abort).await;
        let delete = self.request(leases::DeleteRequest { id: id.into(), sync: false }, namespace, None)?;
        let _ = LeasesClient::new(self.channel.clone()).delete(delete).await;
        Ok(())
    }

    async fn upload(
        &self,
        r: DiffRequest,
        namespace: &str,
        id: &str,
        caller: Caller,
        answers: &mut Option<Streaming<WriteContentResponse>>,
    ) -> Result<Descriptor, Status> {
        let start = Instant::now();
        let gz = match r.media_type.as_str() {
            "" | "application/vnd.oci.image.layer.v1.tar+gzip" => true,
            LAYER => false,
            m => return Err(Status::unimplemented(format!("media type {m}"))),
        };
        let (upper, lower) = changed(&r.left, &r.right)?;
        let latest = r.source_date_epoch.map(|t| t.seconds);

        self.lease(namespace, id).await?;
        let mut client = ContentClient::new(self.channel.clone());
        let (tx, rx) = mpsc::channel::<WriteContentRequest>(8);
        let message =
            |action: WriteAction| WriteContentRequest { action: action.into(), r#ref: id.into(), ..Default::default() };
        tx.try_send(message(WriteAction::Stat)).map_err(|e| Status::internal(e.to_string()))?;
        let request = self.request(ReceiverStream::new(rx), namespace, Some(id))?;
        let answers = answers.insert(client.write(request).await?.into_inner());
        answers.message().await?;

        let piece = message(WriteAction::Write);
        let send = tx.clone();
        let (waiting, runtime) = (caller.clone(), Handle::current());
        let work = blocking(move || {
            let plan = changes::plan(&upper, &lower, latest, &|| waiting.gone())?;
            let laid_out = seconds(start);
            let mut offset = 0;
            let digest = pack(&plan, gz, |data| {
                let n = data.len() as i64;
                let m = WriteContentRequest { offset, data: data.into(), ..piece.clone() };
                offset += n;
                runtime.block_on(async {
                    tokio::select! {
                        biased;
                        () = waiting.left() => Err(Error::other("the caller has gone")),
                        sent = send.send(m) => sent.map_err(|_| Error::other("containerd stopped the upload")),
                    }
                })
            })?;
            Ok::<_, Error>((digest, offset, plan.size, plan.entries.len(), laid_out))
        });
        // Each write is answered. The answers carry the digest so far.
        let mut have = (0, String::new());
        let (diff_id, size, raw, entries, laid_out) = {
            let mut work = std::pin::pin!(work);
            loop {
                tokio::select! {
                    done = &mut work => break done?,
                    a = answers.message() => match a? {
                        Some(a) => have = (a.offset, a.digest),
                        None => return Err(Status::internal("containerd closed the upload")),
                    },
                }
            }
        };
        while have.0 < size || have.1.is_empty() {
            let a = answers.message().await?.ok_or_else(|| Status::internal("the upload ended early"))?;
            have = (a.offset, a.digest);
        }
        go_on(&|| caller.gone())?;
        let digest = have.1;
        let mut labels = r.labels;
        labels.insert(UNCOMPRESSED.into(), diff_id.clone());
        let commit = WriteContentRequest {
            offset: size,
            total: size,
            expected: digest.clone(),
            labels: if gz { labels.clone() } else { HashMap::new() },
            ..message(WriteAction::Commit)
        };
        tx.send(commit).await.map_err(|_| Status::internal("containerd stopped the upload"))?;
        drop(tx);
        match answers.message().await {
            Ok(_) => {}
            // Same layer as before. containerd does not add it to this lease, and the lease
            // that holds it may end at any time. Then make sure it carries the label, which
            // fails if the blob is already gone.
            Err(e) if e.code() == Code::AlreadyExists => {
                let resource = Some(leases::Resource { id: digest.clone(), r#type: "content".into() });
                let add = leases::AddResourceRequest { id: id.into(), resource };
                LeasesClient::new(self.channel.clone()).add_resource(self.request(add, namespace, None)?).await?;
                if gz {
                    let info = Info { digest: digest.clone(), labels, ..Default::default() };
                    let update_mask = Some(prost_types::FieldMask { paths: vec![format!("labels.{UNCOMPRESSED}")] });
                    client
                        .update(self.request(UpdateRequest { info: Some(info), update_mask }, namespace, Some(id))?)
                        .await?;
                }
            }
            Err(e) => return Err(e),
        }
        eprintln!(
            "layerfast: packed {entries} entries, {raw} to {size} bytes in {:.3} s (listing {laid_out:.3} s) {diff_id}",
            seconds(start)
        );
        let media = if gz { format!("{LAYER}+gzip") } else { LAYER.into() };
        Ok(Descriptor { media_type: media, digest, size, annotations: HashMap::new() })
    }

    async fn read(&self, r: ApplyRequest) -> Result<Descriptor, Status> {
        let start = Instant::now();
        if !r.payloads.is_empty() {
            return Err(Status::unimplemented("an encrypted layer"));
        }
        let d = r.diff.ok_or_else(|| Status::unimplemented("no layer given"))?;
        let (root, parents, whiteouts) = target(&r.mounts)?;
        let (algorithm, hash) = d.digest.split_once(':').ok_or_else(|| Status::unimplemented("digest"))?;
        if algorithm != "sha256" || hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Status::unimplemented("digest"));
        }
        let path = self.config.content.join("blobs/sha256").join(hash);
        let (_held, caller) = Caller::new();
        let u = blocking(move || {
            // Content store blobs are written once and then only renamed or deleted.
            let blob = Mapped::new(&File::open(&path)?)?;
            if blob.is_empty() {
                return Err(unsupported("an empty blob"));
            }
            if blob.len() as i64 != d.size {
                return Err(unsupported("a blob of another size"));
            }
            unpack(&blob, format_of(&d.media_type, &blob)?, &root, &parents, whiteouts, r.sync_fs, &|| caller.gone())
        })
        .await?;
        eprintln!("layerfast: unpacked {} to {} bytes in {:.3} s {}", d.size, u.size, seconds(start), u.digest);
        Ok(Descriptor { media_type: LAYER.into(), digest: u.digest, size: u.size as i64, annotations: HashMap::new() })
    }
}

fn namespace<T>(r: &Request<T>) -> Result<String, Status> {
    let n = r.metadata().get("containerd-namespace").and_then(|v| v.to_str().ok());
    n.map(str::to_string).ok_or_else(|| Status::unimplemented("no namespace"))
}

#[tonic::async_trait]
impl Diff for Arc<Service> {
    async fn apply(&self, r: Request<ApplyRequest>) -> Result<Response<ApplyResponse>, Status> {
        let _busy = Busy::new();
        match self.read(r.into_inner()).await {
            Ok(d) => Ok(Response::new(ApplyResponse { applied: Some(d) })),
            Err(e) => Err(decline("unpacking", e.message())),
        }
    }

    async fn diff(&self, r: Request<DiffRequest>) -> Result<Response<DiffResponse>, Status> {
        let _busy = Busy::new();
        let ns = namespace(&r)?;
        match self.write(r.into_inner(), ns).await {
            Ok(d) => Ok(Response::new(DiffResponse { diff: Some(d) })),
            Err(e) => Err(decline("packing", e.message())),
        }
    }
}

/// `2026-12-25T10:00:00Z` for seconds since 1970.
fn rfc3339(secs: u64) -> String {
    let (days, rest) = ((secs / 86400) as i64, secs % 86400);
    // Days to date, after Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest / 60 % 60, rest % 60)
}

/// Serves the one connection on standard input, until the front says to stop.
pub async fn work(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    unsafe {
        libc::prctl(libc::PR_SET_NAME, c"layerfast-work".as_ptr());
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
    }
    // The front survives when memory runs out, and containerd takes over.
    let _ = std::fs::write("/proc/self/oom_score_adj", "500");
    let mut term = signal(SignalKind::terminate())?;
    let stream = StdStream::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    stream.set_nonblocking(true)?;
    let stream = UnixStream::from_std(stream)?;
    let target = config.containerd.clone();
    let channel = Endpoint::from_static("http://containerd")
        .initial_stream_window_size(1 << 24)
        .initial_connection_window_size(1 << 24)
        .connect_with_connector_lazy(tower::service_fn(move |_: Uri| {
            let target = target.clone();
            async move { UnixStream::connect(target).await.map(hyper_util::rt::TokioIo::new) }
        }));
    // Names of uploads and leases outlive this process, so start from the clock.
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos() as u64;
    let (_alive, mut idle) = mpsc::channel(1);
    let service = Service { config, channel, refs: AtomicU64::new(now), _alive };
    let incoming = tokio_stream::once(Ok::<_, Error>(stream)).chain(tokio_stream::pending());
    Server::builder()
        .add_service(DiffServer::new(Arc::new(service)).max_decoding_message_size(16 << 20))
        .serve_with_incoming_shutdown(incoming, async move { _ = term.recv().await })
        .await?;
    // Uploads whose callers have gone may still be being removed.
    let _ = tokio::time::timeout(Duration::from_secs(2), idle.recv()).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn mount(kind: &str, source: &str, options: &[&str]) -> Mount {
        let options = options.iter().map(|o| o.to_string()).collect();
        Mount { r#type: kind.into(), source: source.into(), target: String::new(), options }
    }

    #[test]
    fn dates() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_798_156_799), "2026-12-24T23:59:59Z");
    }

    #[test]
    fn stops_when_the_caller_has_gone() {
        let (held, caller) = Caller::new();
        let list = || changes::plan(Path::new("src"), &[], None, &|| caller.gone());
        assert!(list().is_ok());
        drop(held);
        assert!(list().is_err());
    }

    #[test]
    fn finds_the_changed_layer() {
        let one = mount("bind", "/1", &["ro", "rbind"]);
        let two = mount("overlay", "overlay", &["index=off", "redirect_dir=off", "lowerdir=/2:/1"]);
        let run = mount("overlay", "overlay", &["workdir=/w", "upperdir=/3", "lowerdir=/2:/1"]);
        let ok = |l: &[Mount], r: &Mount| changed(l, std::slice::from_ref(r)).unwrap();
        assert_eq!(ok(&[], &one), ("/1".into(), vec![]));
        assert_eq!(ok(&[one.clone()], &two), ("/2".into(), vec!["/1".into()]));
        assert_eq!(ok(&[two.clone()], &run), ("/3".into(), vec!["/2".into(), "/1".into()]));
        assert!(changed(&[one], &[run]).is_err());
        assert!(changed(&[], &[two]).is_err());
        assert!(overlay(&mount("overlay", "overlay", &["metacopy=on"])).is_err());
    }

    #[test]
    fn finds_the_target() {
        // With several layers at once containerd gives the directory alone, as an overlay.
        let (root, parents, w) = target(&[mount("overlay", "overlay", &["rw", "upperdir=/3"])]).unwrap();
        assert!(root == Path::new("/3") && parents.is_empty() && w == Whiteouts::Overlay);
        assert!(target(&[mount("bind", "/1", &["rw", "rbind"])]).is_ok());
        assert!(target(&[mount("bind", "/1", &["ro", "rbind"])]).is_err());
        assert!(target(&[mount("overlay", "overlay", &["lowerdir=/2:/1"])]).is_err());
    }
}
