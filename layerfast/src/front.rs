//! The process that containerd talks to. It passes each request to a worker
//! process, and answers "not implemented" if that one dies, so that containerd
//! does the layer itself. Alone, a dead service would fail the build or pull.
use crate::service::proto::containerd::services::diff::v1 as diff;
use crate::service::{self, Config, decline};
use crate::unpack::wipe;
use diff::diff_client::DiffClient;
use diff::diff_server::{Diff, DiffServer};
use diff::{ApplyRequest, ApplyResponse, DiffRequest, DiffResponse};
use std::io::{Error, Result as IoResult};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener as StdListener, UnixStream as StdStream};
use std::path::Path;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::{Notify, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tonic::{Code, Request, Response, Status};

/// A worker that dies sooner than this is started again only after this long.
const SHORT: Duration = Duration::from_secs(1);
/// How long a worker may take to remove unfinished uploads at the end.
const LAST_WORDS: Duration = Duration::from_secs(4);

#[derive(Clone)]
struct Worker {
    number: u64,
    channel: Channel,
    kill: Arc<Notify>,
}

/// Requests under way, and whether this process is about to end.
#[derive(Default)]
struct Load {
    requests: usize,
    ending: bool,
}

struct Front {
    worker: watch::Receiver<Option<Worker>>,
    load: Arc<watch::Sender<Load>>,
}

/// Counts one request until it is dropped.
struct Counted(Arc<watch::Sender<Load>>);

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.send_modify(|l| l.requests -= 1);
    }
}

/// The same body, with the headers that containerd's services read.
fn copy<T>(r: Request<T>) -> Request<T> {
    let (from, _, body) = r.into_parts();
    let mut to = Request::new(body);
    for name in ["containerd-namespace", "containerd-lease"] {
        if let Some(v) = from.get(name) {
            to.metadata_mut().insert(name, v.clone());
        }
    }
    to
}

impl Front {
    fn worker(&self) -> Result<(Worker, Counted), Status> {
        if self.load.borrow().ending {
            return Err(Status::unavailable("the service is ending"));
        }
        let w = self.worker.borrow().clone().ok_or_else(|| Status::unavailable("the worker is being restarted"))?;
        self.load.send_modify(|l| l.requests += 1);
        Ok((w, Counted(self.load.clone())))
    }

    /// Returns when `w` has ended. After that nothing of it writes to the disk.
    async fn end(&self, w: &Worker) {
        w.kill.notify_one();
        let same = |now: &Option<Worker>| now.as_ref().is_some_and(|n| n.number == w.number);
        let _ = self.worker.clone().wait_for(|now| !same(now)).await;
    }
}

/// Whether the worker gave this answer itself, having cleaned up.
fn answered(e: &Status) -> bool {
    e.code() == Code::Unimplemented
}

#[tonic::async_trait]
impl Diff for Front {
    async fn apply(&self, r: Request<ApplyRequest>) -> Result<Response<ApplyResponse>, Status> {
        let no = |e: Status| decline("unpacking", e.message());
        let root = service::target(&r.get_ref().mounts).map_err(|e| no(e.into()))?.0;
        // Only a directory that was empty may be emptied again.
        if std::fs::read_dir(&root).map_err(|e| no(e.into()))?.next().is_some() {
            return Err(no(Status::unimplemented("the target is not empty")));
        }
        let (worker, _counted) = self.worker().map_err(no)?;
        match DiffClient::new(worker.channel.clone()).apply(copy(r)).await {
            Err(e) if !answered(&e) => {
                self.end(&worker).await;
                let wiped = tokio::task::spawn_blocking(move || wipe(&root)).await;
                match wiped.map_err(Error::other).and_then(|r| r) {
                    Ok(()) => Err(decline("unpacking", "the worker ended")),
                    Err(e) => Err(Status::internal(format!("layerfast: cannot empty the target again: {e}"))),
                }
            }
            r => r,
        }
    }

    async fn diff(&self, r: Request<DiffRequest>) -> Result<Response<DiffResponse>, Status> {
        let (worker, _counted) = self.worker().map_err(|e| decline("packing", e.message()))?;
        match DiffClient::new(worker.channel).diff(copy(r)).await {
            // The unfinished upload goes with its lease.
            Err(e) if !answered(&e) => Err(decline("packing", "the worker ended")),
            r => r,
        }
    }
}

/// Starts a worker that serves one connection, on its standard input.
fn start(config: &Config) -> IoResult<(Child, Channel)> {
    let (ours, theirs) = StdStream::pair()?;
    ours.set_nonblocking(true)?;
    let ours = Mutex::new(Some(UnixStream::from_std(ours)?));
    // The running binary, even if the file has been replaced since.
    let child = Command::new("/proc/self/exe")
        .arg0("layerfast")
        .arg("work")
        .arg("--containerd")
        .arg(&config.containerd)
        .arg("--content")
        .arg(&config.content)
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .kill_on_drop(true)
        .spawn()?;
    // There is one connection. A second attempt means that the worker is gone.
    let channel =
        Endpoint::from_static("http://worker").connect_with_connector_lazy(tower::service_fn(move |_: Uri| {
            let stream = ours.lock().unwrap().take();
            async move { stream.map(hyper_util::rt::TokioIo::new).ok_or_else(|| Error::other("the worker ended")) }
        }));
    Ok((child, channel))
}

/// Keeps a worker running until `stop`.
async fn supervise(config: Config, tx: watch::Sender<Option<Worker>>, mut stop: oneshot::Receiver<()>) {
    for number in 0.. {
        let began = Instant::now();
        match start(&config) {
            Ok((mut child, channel)) => {
                let kill = Arc::new(Notify::new());
                tx.send_replace(Some(Worker { number, channel, kill: kill.clone() }));
                tokio::select! {
                    biased;
                    s = child.wait() => eprintln!("layerfast: the worker ended: {s:?}"),
                    () = kill.notified() => {
                        let _ = child.kill().await;
                        eprintln!("layerfast: the worker was ended after a failed request");
                    }
                    _ = &mut stop => {
                        // Without its connection the worker has nothing to wait for.
                        tx.send_replace(None);
                        if let Some(pid) = child.id() {
                            unsafe { libc::kill(pid as i32, libc::SIGTERM) };
                        }
                        let _ = tokio::time::timeout(LAST_WORDS, child.wait()).await;
                        return;
                    }
                }
                tx.send_replace(None);
            }
            Err(e) => eprintln!("layerfast: cannot start a worker: {e}"),
        }
        if began.elapsed() < SHORT {
            tokio::select! { () = tokio::time::sleep(SHORT) => {}, _ = &mut stop => return }
        }
    }
}

/// The socket systemd listens on for us. It keeps requests waiting while this
/// process restarts, where a missing socket would fail them.
fn given() -> Option<IoResult<StdListener>> {
    let is = |name: &str, value: &str| std::env::var(name).is_ok_and(|v| v == value);
    (is("LISTEN_PID", &std::process::id().to_string()) && is("LISTEN_FDS", "1")).then(|| {
        unsafe { libc::fcntl(3, libc::F_SETFD, libc::FD_CLOEXEC) };
        Ok(unsafe { StdListener::from_raw_fd(3) })
    })
}

fn listen(socket: &Path) -> IoResult<StdListener> {
    if let Some(dir) = socket.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let _ = std::fs::remove_file(socket);
    let l = StdListener::bind(socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

/// Returns once told to end and done with every request and worker. containerd waits only a
/// second or so for a new connection, so until then new requests are answered, with "no".
async fn finished(
    (mut term, mut int): (Signal, Signal),
    load: Arc<watch::Sender<Load>>,
    stop: oneshot::Sender<()>,
    workers: JoinHandle<()>,
) {
    tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
    load.send_modify(|l| l.ending = true);
    let _ = load.subscribe().wait_for(|l| l.requests == 0).await;
    let _ = stop.send(());
    let _ = workers.await;
}

/// Must run on the main thread: the worker ends when the thread that started it does.
pub async fn serve(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let signals = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?);
    let given = given();
    let own = given.is_none().then(|| config.socket.clone());
    let listener = given.unwrap_or_else(|| listen(&config.socket))?;
    listener.set_nonblocking(true)?;
    eprintln!("layerfast: listening on {}", config.socket.display());
    let (tx, worker) = watch::channel(None);
    let (stop, stopped) = oneshot::channel();
    let mut first = worker.clone();
    let workers = tokio::spawn(supervise(config, tx, stopped));
    let _ = tokio::time::timeout(SHORT, first.wait_for(Option::is_some)).await;
    let load = Arc::<watch::Sender<Load>>::default();
    // After this, new connections wait in systemd's socket for the next process.
    Server::builder()
        .add_service(DiffServer::new(Front { worker, load: load.clone() }).max_decoding_message_size(16 << 20))
        .serve_with_incoming_shutdown(
            UnixListenerStream::new(UnixListener::from_std(listener)?),
            finished(signals, load, stop, workers),
        )
        .await?;
    if let Some(socket) = own {
        let _ = std::fs::remove_file(socket);
    }
    Ok(())
}
