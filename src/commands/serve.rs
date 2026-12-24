use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tdlib_rs::enums::{AuthorizationState, Update};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::JoinSet;

use crate::client::{Synced, TdLibClient, TelegramClient};
use crate::credentials::tg_data_dir;
use crate::error::{Result, TgError};
use crate::faults::{self, Fault, Faults, Task, in_task};
use crate::files_limit;
use crate::reaction_poll::{self, PollSource};
use crate::serve::{self, RequestEnvelope, ResponseEnvelope, StreamEvent};

/// Maximum time to wait for in-flight per-connection tasks to drain after the
/// listener stops accepting new connections.
const SHUTDOWN_DRAIN_SECS: u64 = 5;

/// How long into that drain a media send is still waited for: a file that is
/// all but there gets its confirmation, and an upload that is not is answered
/// as not confirmed while its connection still can be.
const UPLOAD_GRACE_SECS: u64 = 3;
const _: () = assert!(UPLOAD_GRACE_SECS < SHUTDOWN_DRAIN_SECS);

/// Maximum time to wait for the reaction poll to end once the drain is over.
const POLLER_STOP_SECS: u64 = 2;

/// Maximum byte length of a single NDJSON request line. Any peer that can
/// open the socket can send arbitrary input, so this cap is what stops a
/// malicious or buggy client from OOM-ing the long-lived daemon.
const MAX_REQUEST_LINE_BYTES: usize = 1_048_576; // 1 MiB

/// What a connection needs besides the client, for what it does without it: the
/// channel TDLib's updates are broadcast on, which `subscribe` serves, and the
/// switch that ends every subscription, and every wait for an upload, at
/// shutdown.
///
/// The update channel is taken from the client BEFORE the client goes behind
/// its lock, which is what lets a subscription read updates while a slow
/// `download` or `sync` holds the lock for minutes.
#[derive(Clone)]
pub struct Subscriptions {
    updates: broadcast::Sender<Update>,
    shutdown: watch::Receiver<bool>,
}

impl Subscriptions {
    pub fn new(updates: broadcast::Sender<Update>, shutdown: watch::Receiver<bool>) -> Self {
        Self { updates, shutdown }
    }
}

/// The client `tg serve` owns: what it asks of one besides answering requests and the poll.
#[async_trait]
pub trait ServedClient: TelegramClient + PollSource + 'static {
    async fn start(&mut self) -> Result<()>;
    async fn limit_files(&self, max_mib: Option<u32>) -> Result<()>;
    async fn wait_for_sync(&mut self) -> Synced;
    fn updates(&self) -> broadcast::Sender<Update>;
    async fn shutdown(&mut self);
}

#[async_trait]
impl ServedClient for TdLibClient {
    async fn start(&mut self) -> Result<()> {
        TdLibClient::start(self).await
    }
    async fn limit_files(&self, max_mib: Option<u32>) -> Result<()> {
        TdLibClient::limit_files(self, max_mib).await
    }
    async fn wait_for_sync(&mut self) -> Synced {
        TdLibClient::wait_for_sync(self).await
    }
    fn updates(&self) -> broadcast::Sender<Update> {
        TdLibClient::updates(self)
    }
    async fn shutdown(&mut self) {
        TdLibClient::shutdown(self).await
    }
}

/// Where `tg serve` listens, whether it polls, and how much TDLib keeps of what it downloads.
struct Setup {
    path: PathBuf,
    read_path: Option<PathBuf>,
    /// The poll's timing; `None`: it is off.
    poll: Option<reaction_poll::Timing>,
    /// The most TDLib keeps of what it downloads, in MiB; `None`: everything.
    files_max_mib: Option<u32>,
}

/// Run the long-lived serve loop until SIGTERM/SIGINT or unrecoverable error.
///
/// Takes ownership of `client` and is responsible for shutting it down on exit.
pub async fn run(client: TdLibClient) -> Result<()> {
    let path = serve::socket_path().ok_or_else(|| {
        TgError::Other("TG_SERVE_SOCKET is empty; refusing to start tg serve".to_string())
    })?;
    let read_path = serve::read_socket_path();
    if read_path.as_deref() == Some(path.as_path()) {
        return Err(TgError::Other(format!(
            "{} names the same path as the full socket ({}); refusing to start tg serve",
            serve::READ_SOCKET_ENV,
            path.display()
        )));
    }

    // Read before anything starts, so a bad value refuses to serve rather than half-starting.
    let poll = match reaction_poll::setting(std::env::var_os(reaction_poll::ENV).as_deref())? {
        reaction_poll::Setting::On => Some(reaction_poll::Timing::default()),
        reaction_poll::Setting::Off => None,
    };
    let setup = Setup {
        path,
        read_path,
        poll,
        files_max_mib: files_limit::setting(std::env::var_os(files_limit::ENV).as_deref())?,
    };

    let faults = Faults::from_env(
        std::env::var_os(faults::ENV).as_deref(),
        tg_data_dir().join("faults"),
    );
    faults.report_panics();
    let served = serve_until(client, setup, stop_signal, &faults).await;
    faults.finish(faults::FINISH_TIMEOUT).await;
    served
}

/// Install the handlers of the signals that stop `tg serve`; what is returned resolves with the
/// first of them.
fn stop_signal() -> Result<impl Future<Output = ()>> {
    let mut sigterm = signal(SignalKind::terminate())
        .map_err(|e| TgError::Other(format!("install sigterm handler: {e}")))?;
    let mut sigint = signal(SignalKind::interrupt())
        .map_err(|e| TgError::Other(format!("install sigint handler: {e}")))?;
    Ok(async move {
        tokio::select! {
            _ = sigterm.recv() => {}
            _ = sigint.recv() => {}
        }
    })
}

/// Serve on `client` until what `stop` returns resolves. `stop` is called once the sockets are
/// bound: until then a signal ends the process as it would any other.
async fn serve_until<C: ServedClient, S: Future<Output = ()>>(
    mut client: C,
    setup: Setup,
    stop: impl FnOnce() -> Result<S>,
    faults: &Faults,
) -> Result<()> {
    let Setup {
        path,
        read_path,
        poll,
        files_max_mib,
    } = setup;

    prepare_sockets(&path, read_path.as_deref())
        .await
        .inspect_err(|e| faults.report(Fault::SocketUnprepared(e.into())))?;

    // Attached before TDLib starts, so nothing it says of itself is missed.
    let tdlib = faults.is_on().then(|| client.updates().subscribe());
    let started = start_and_bind(
        &mut client,
        &path,
        read_path.as_deref(),
        files_max_mib,
        stop,
        faults,
    )
    .await;
    let ((listener, read_listener), stop) = match started {
        Ok(started) => started,
        Err(e) => {
            // A process that exits with its TDLib client open may crash in TDLib's teardown.
            client.shutdown().await;
            return Err(e);
        }
    };

    // A subscription never ends on its own, so shutdown has to end it: without
    // this switch every live subscriber would hold the drain below for its full
    // timeout, eating into the stop budget TDLib's own close needs.
    let (stop_subscriptions, shutdown) = watch::channel(false);
    let subscriptions = Subscriptions::new(client.updates(), shutdown);
    let client_arc = Arc::new(Mutex::new(client));

    if let Some(tdlib) = tdlib {
        tokio::spawn(report_tdlib_closing(
            tdlib,
            subscriptions.shutdown.clone(),
            faults.clone(),
        ));
    }

    // The reaction poll takes the client lock only while it reads or polls one chat, and ends with
    // the subscriptions at shutdown: it must be gone before the client is reclaimed below, so it
    // starts only once nothing between here and that point can return early.
    let poller = match poll {
        Some(timing) => Some(tokio::spawn(in_task(
            Task::ReactionPoll,
            reaction_poll::Poller::new(
                client_arc.clone(),
                subscriptions.updates.subscribe(),
                subscriptions.shutdown.clone(),
                timing,
                Box::new(|| chrono::Utc::now().timestamp()),
                faults.clone(),
            )
            .run(),
        ))),
        None => {
            eprintln!("tg serve: reaction poll off ({}=off)", reaction_poll::ENV);
            None
        }
    };

    // Returns once it has stopped accepting: both listeners are gone.
    let mut tasks = accept_until(
        listener,
        read_listener,
        client_arc.clone(),
        subscriptions,
        faults.clone(),
        stop,
    )
    .await;

    // End every subscription, and drain.
    stop_subscriptions.send_replace(true);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(SHUTDOWN_DRAIN_SECS), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    if let Some(mut poller) = poller {
        // It has seen the switch: it is gone at once from a wait, and within one chat's poll
        // from the middle of a round.
        match tokio::time::timeout(Duration::from_secs(POLLER_STOP_SECS), &mut poller).await {
            Ok(Ok(_)) => {}
            // The panic's own message went to stderr when it happened.
            Ok(Err(e)) if e.is_panic() => eprintln!("tg serve: the reaction poll had panicked"),
            Ok(Err(_)) => {}
            Err(_) => {
                poller.abort();
                let _ = poller.await;
            }
        }
    }

    // Reclaim client and shut down TDLib cleanly.
    let mut client = reclaim(client_arc, faults)?;
    client.shutdown().await;

    remove_sockets(&path, read_path.as_deref());

    Ok(())
}

/// Everything that can fail once TDLib was asked to start: start it, wait for its sync, bind the
/// sockets, call `stop`. On an error no socket is left, and the client is the caller's to shut
/// down.
async fn start_and_bind<C: ServedClient, S>(
    client: &mut C,
    path: &Path,
    read_path: Option<&Path>,
    files_max_mib: Option<u32>,
    stop: impl FnOnce() -> Result<S>,
    faults: &Faults,
) -> Result<(Listeners, S)> {
    // Initialize TDLib once and wait for the post-auth update sync so every
    // request served from here on sees a fully-synced cache.
    client
        .start()
        .await
        .inspect_err(|e| faults.report(Fault::TdlibNotStarted(e.into())))?;
    match client.wait_for_sync().await {
        Synced::TimedOut { online: true } => faults.report(Fault::TdlibNotSynced),
        // Without a network there is nothing to sync with.
        Synced::Done | Synced::TimedOut { online: false } | Synced::Interrupted => {}
    }
    // Messages go on without it: the files only grow, as they do with no limit.
    if let Err(e) = client.limit_files(files_max_mib).await {
        eprintln!("tg serve: TDLib did not take the limit on its files: {e}");
        faults.report(Fault::FilesNotLimited((&e).into()));
    }

    let listeners = bind_sockets(path, read_path)
        .inspect_err(|e| faults.report(Fault::SocketUnbound(e.into())))?;
    let stop = stop().inspect_err(|_| remove_sockets(path, read_path))?;
    Ok((listeners, stop))
}

/// Take the client back from behind its lock, which no task may hold any more.
fn reclaim<C>(client: Arc<Mutex<C>>, faults: &Faults) -> Result<C> {
    Arc::try_unwrap(client).map(Mutex::into_inner).map_err(|_| {
        faults.report(Fault::ClientNotReclaimed);
        TgError::Other("could not reclaim TDLib client at shutdown".to_string())
    })
}

/// Report TDLib closing while `tg serve` runs, which nothing else would notice: every request
/// fails from then on. Ends at shutdown, before `tg serve` closes TDLib itself.
async fn report_tdlib_closing(
    mut updates: broadcast::Receiver<Update>,
    mut shutdown: watch::Receiver<bool>,
    faults: Faults,
) {
    let mut logged_out = false;
    loop {
        let update = tokio::select! {
            biased;
            _ = shutdown.wait_for(|stop| *stop) => return,
            update = updates.recv() => update,
        };
        let state = match update {
            Ok(Update::AuthorizationState(update)) => update.authorization_state,
            // Closed is the last update there is, so falling behind cannot lose it.
            Ok(_) | Err(RecvError::Lagged(_)) => continue,
            // The client is gone, and `tg serve` with it.
            Err(RecvError::Closed) => return,
        };
        match state {
            AuthorizationState::LoggingOut => logged_out = true,
            AuthorizationState::Closed => {
                return faults.report(Fault::TdlibClosed { logged_out });
            }
            _ => {}
        }
    }
}

/// Accept connections on both sockets until `stop` resolves, each served on a
/// task of its own with the [`serve::Access`] of the socket it came in on.
/// Returns the tasks of the connections still open, for the caller to drain;
/// the listeners are dropped on return, so nothing more is accepted.
async fn accept_until<C: TelegramClient + 'static>(
    listener: UnixListener,
    read_listener: Option<UnixListener>,
    client: Arc<Mutex<C>>,
    subscriptions: Subscriptions,
    faults: Faults,
    stop: impl Future<Output = ()>,
) -> JoinSet<()> {
    let mut tasks = JoinSet::new();
    tokio::pin!(stop);
    loop {
        let (accepted, access) = tokio::select! {
            res = listener.accept() => (res, serve::Access::Full),
            res = accept_on(read_listener.as_ref()) => (res, serve::Access::Read),
            // A finished task keeps its memory until it is joined. How it ended needs no
            // reading: the hook in `faults.rs` has already reported a panic.
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
            _ = &mut stop => return tasks,
        };
        match accepted {
            Ok((stream, _)) => {
                let client = client.clone();
                let subscriptions = subscriptions.clone();
                tasks.spawn(in_task(Task::Connection, async move {
                    // No fault: the client went away, or sent what is no request.
                    if let Err(e) = handle_connection(stream, client, subscriptions, access).await {
                        eprintln!("tg serve: connection error: {e}");
                    }
                }));
            }
            Err(e) => not_accepted(&e, &faults),
        }
    }
}

/// A connection that could not be accepted: a fault, unless its client was gone before it could
/// be.
fn not_accepted(e: &std::io::Error, faults: &Faults) {
    if e.kind() != ErrorKind::ConnectionAborted {
        faults.report(Fault::SocketNotAccepted(e.into()));
    }
    eprintln!("tg serve: accept error: {e}");
}

/// Accept on `listener`, or wait forever when there is none.
async fn accept_on(
    listener: Option<&UnixListener>,
) -> std::io::Result<(UnixStream, tokio::net::unix::SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// The full socket's listener and, where there is one, the read socket's.
type Listeners = (UnixListener, Option<UnixListener>);

/// Bind the full socket and, where there is one, the read socket: both or neither.
fn bind_sockets(path: &Path, read_path: Option<&Path>) -> Result<Listeners> {
    let listener = bind_socket(path)?;
    eprintln!("tg serve: listening at {}", path.display());
    let Some(read_path) = read_path else {
        return Ok((listener, None));
    };
    match bind_socket(read_path) {
        Ok(read_listener) => {
            eprintln!("tg serve: reads only at {}", read_path.display());
            Ok((listener, Some(read_listener)))
        }
        Err(e) => {
            // Clean up the full socket before bailing.
            drop(listener);
            let _ = std::fs::remove_file(path);
            Err(e)
        }
    }
}

/// Remove the files of the sockets `tg serve` bound. One that stays is no more than a line on
/// stderr: the next start removes it.
fn remove_sockets(path: &Path, read_path: Option<&Path>) {
    for path in std::iter::once(path).chain(read_path) {
        if let Err(e) = std::fs::remove_file(path)
            && e.kind() != ErrorKind::NotFound
        {
            eprintln!("tg serve: socket {} not removed: {e}", path.display());
        }
    }
}

/// Bind a socket at `path` under a restrictive umask, so it is created with
/// mode 0600 atomically — no window where another local user can connect to a
/// world-accessible socket. Then chmod it 0600 again, as defense in depth:
/// failure is fatal, since without 0600 we refuse to serve.
fn bind_socket(path: &Path) -> Result<UnixListener> {
    let listener = bind_with_restricted_umask(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
        // Clean up before bailing.
        let _ = std::fs::remove_file(path);
        TgError::Other(format!("failed to chmod socket {}: {e}", path.display()))
    })?;
    Ok(listener)
}

/// Bind a `UnixListener` at `path` with the process umask temporarily set to
/// `0o077`, so the socket file is created mode `0600` from the kernel's
/// perspective with no race window. Restores the prior umask before returning.
fn bind_with_restricted_umask(path: &Path) -> Result<UnixListener> {
    // SAFETY: libc::umask is process-global. This runs during single-threaded
    // server startup before any tasks are spawned, so there is no concurrent
    // filesystem caller whose umask we could trample.
    let prev = unsafe { libc::umask(0o077) };
    let result = UnixListener::bind(path).map_err(TgError::Io);
    unsafe {
        libc::umask(prev);
    }
    result
}

/// [`prepare_socket_path`], for each socket there is.
async fn prepare_sockets(path: &Path, read_path: Option<&Path>) -> Result<()> {
    prepare_socket_path(path).await?;
    match read_path {
        Some(read_path) => prepare_socket_path(read_path).await,
        None => Ok(()),
    }
}

/// Prepare the socket path: detect "already running", remove stale sockets,
/// and ensure the parent directory exists.
///
/// A socket is considered "stale" only when `connect()` returns
/// `ConnectionRefused` (no listener is attached to it). Any other error
/// — timeout, permission denied, ENOTSOCK, etc. — is treated as
/// "possibly running" and causes us to refuse to start. This avoids the
/// dangerous case where a slow-but-alive server's socket gets unlinked
/// because we couldn't connect within the timeout, allowing two `tg serve`
/// processes to compete for the same TDLib database.
pub async fn prepare_socket_path(path: &Path) -> Result<()> {
    if path.exists() {
        // Only consider unlinking if the path is actually a Unix socket. A
        // regular file at the socket path is somebody else's data and must
        // not be removed — refuse to start instead. This also normalises
        // platform differences: on Linux, connect() to a non-socket can
        // return ECONNREFUSED, which would otherwise trick us into deleting
        // unrelated files.
        let meta = std::fs::metadata(path)?;
        if !meta.file_type().is_socket() {
            return Err(TgError::Other(format!(
                "tg serve: path {} exists and is not a socket; refusing to start",
                path.display()
            )));
        }

        match tokio::time::timeout(
            std::time::Duration::from_millis(250),
            UnixStream::connect(path),
        )
        .await
        {
            Ok(Ok(_)) => {
                return Err(TgError::Other(format!(
                    "tg serve: already running at {}",
                    path.display()
                )));
            }
            Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => {
                // Real socket with no listener — safe to remove.
                std::fs::remove_file(path)?;
            }
            Ok(Err(e)) => {
                return Err(TgError::Other(format!(
                    "tg serve: socket at {} exists but connect failed unexpectedly ({e}); refusing to start",
                    path.display()
                )));
            }
            Err(_) => {
                return Err(TgError::Other(format!(
                    "tg serve: socket at {} exists and connect timed out; another server may be running. \
                     Refusing to remove. If you are sure no server is running, delete the file manually.",
                    path.display()
                )));
            }
        }
    }

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    Ok(())
}

/// Read newline-delimited request envelopes from `stream`, dispatch each
/// against the shared client (serializing access through the mutex), and
/// write the response back. Returns when the peer closes the connection.
///
/// The client lock is held for the dispatch alone: a `send` with files is
/// waited for without it, so an upload holds up its own connection and no
/// other.
///
/// A `subscribe` request turns the rest of the connection into an event
/// stream (see [`run_subscription`]); it is answered here, never by the
/// dispatcher, and never takes the client lock.
///
/// A command `access` does not allow is refused here, before it reaches the
/// dispatcher or the client lock.
pub async fn handle_connection<C: TelegramClient>(
    stream: UnixStream,
    client: Arc<Mutex<C>>,
    subscriptions: Subscriptions,
    access: serve::Access,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);

    loop {
        let mut line = String::new();
        match read_line_bounded(&mut reader, &mut line, MAX_REQUEST_LINE_BYTES).await {
            Ok(false) => break, // peer closed
            Ok(true) => {}
            Err(LineError::TooLong) => {
                // Tell the peer what happened, then drop them. Continuing to
                // parse on the same stream is dangerous — we don't know where
                // we are in the request framing.
                let resp = ResponseEnvelope::err(
                    serde_json::Value::Null,
                    format!(
                        "request line exceeds {MAX_REQUEST_LINE_BYTES}-byte limit; connection closed"
                    ),
                );
                let _ = write_response(&mut write, &resp).await;
                break;
            }
            Err(LineError::Io(e)) => return Err(TgError::Io(e)),
        }

        if line.trim().is_empty() {
            continue;
        }

        let response = match serde_json::from_str::<RequestEnvelope>(&line) {
            Ok(req) if !access.allows(&req.cmd) => ResponseEnvelope::err(
                req.id,
                format!(
                    "`{}` is not served on the read-only socket, which takes only reads",
                    req.cmd
                ),
            ),
            Ok(req) if req.cmd == serve::SUBSCRIBE_CMD => {
                // Attach to the channel BEFORE the ack, so every update after
                // the ack reaches this subscriber.
                let updates = subscriptions.updates.subscribe();
                write_response(&mut write, &serve::subscribe_ack(req.id)).await?;
                return run_subscription(
                    updates,
                    &mut reader,
                    &mut write,
                    serve::HEARTBEAT_INTERVAL,
                    subscriptions.shutdown,
                )
                .await;
            }
            Ok(req) => {
                let dispatched = {
                    let guard = client.lock().await;
                    serve::dispatch(&*guard, req).await
                };
                dispatched
                    .response(uploads_cut(subscriptions.shutdown.clone()))
                    .await
            }
            Err(e) => {
                let id = extract_id(&line);
                ResponseEnvelope::err(id, format!("invalid request: {e}"))
            }
        };
        write_response(&mut write, &response).await?;
    }
    Ok(())
}

/// Resolves once `tg serve`, shutting down, waits for no upload any more. For
/// one TDLib was handed when the shutdown had begun that is at once: nothing
/// says how much of the drain is left.
async fn uploads_cut(mut shutdown: watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    // An error says the switch itself is gone, which only happens when serve is
    // going away anyway.
    let _ = shutdown.wait_for(|stop| *stop).await;
    tokio::time::sleep(Duration::from_secs(UPLOAD_GRACE_SECS)).await;
}

/// Carry TDLib updates to one subscriber as [`StreamEvent`] frames until the
/// subscriber closes its end (`Ok`), a write to it fails (`Err`), or serve
/// shuts down (`Ok`).
///
/// - Every update that maps to an event is written as one line, flushed.
/// - A receiver that fell behind the broadcast channel writes one `lagged`
///   frame with the number of updates it lost, then carries on.
/// - A `heartbeat` frame goes out every `heartbeat`, starting one interval
///   after the ack. Its only job is to fail when the peer is gone.
/// - Anything the peer sends after `subscribe` is read and discarded: reading
///   is how its close is noticed, and a subscribed connection takes no further
///   requests.
///
/// It holds no client lock at any point; `updates` is all it reads.
async fn run_subscription<R, W>(
    mut updates: broadcast::Receiver<Update>,
    peer: &mut R,
    write: &mut W,
    heartbeat: Duration,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + heartbeat, heartbeat);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut discard = [0u8; 1024];

    loop {
        let event = tokio::select! {
            received = updates.recv() => match received {
                Ok(update) => match StreamEvent::from_update(&update) {
                    Some(event) => event,
                    None => continue,
                },
                Err(RecvError::Lagged(skipped)) => StreamEvent::Lagged { skipped },
                Err(RecvError::Closed) => {
                    return Err(TgError::Other(
                        "subscription ended: the TDLib update channel closed".to_string(),
                    ));
                }
            },
            _ = ticks.tick() => StreamEvent::Heartbeat {},
            read = peer.read(&mut discard) => match read {
                Ok(0) => return Ok(()),
                Ok(_) => continue,
                Err(e) => {
                    return Err(TgError::Other(format!(
                        "subscription ended: reading from the subscriber failed: {e}"
                    )));
                }
            },
            // Also resolves if the switch itself is gone, which only happens
            // when serve is going away anyway.
            _ = shutdown.wait_for(|stop| *stop) => return Ok(()),
        };

        let line = event.to_line()?;
        let written = async {
            write.write_all(line.as_bytes()).await?;
            write.flush().await
        };
        if let Err(e) = written.await {
            return Err(TgError::Other(format!(
                "subscription ended: could not write {}: {e}",
                line.trim_end()
            )));
        }
    }
}

async fn write_response<W: AsyncWriteExt + Unpin>(
    write: &mut W,
    response: &ResponseEnvelope,
) -> Result<()> {
    let mut out = serde_json::to_string(response)?;
    out.push('\n');
    write.write_all(out.as_bytes()).await?;
    write.flush().await?;
    Ok(())
}

#[derive(Debug)]
enum LineError {
    Io(std::io::Error),
    TooLong,
}

impl From<std::io::Error> for LineError {
    fn from(e: std::io::Error) -> Self {
        LineError::Io(e)
    }
}

/// Read one `\n`-terminated line into `out`, capping at `max` bytes. Returns
/// `Ok(true)` if a line was read (with trailing `\r?\n` stripped), `Ok(false)`
/// on EOF before any bytes, and `Err(TooLong)` if the line exceeded the cap.
/// On `TooLong`, the over-budget bytes have been consumed from the reader.
async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut String,
    max: usize,
) -> std::result::Result<bool, LineError> {
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            // EOF
            if buf.is_empty() {
                return Ok(false);
            } else {
                // Partial line at EOF — return what we have.
                push_decoded(&buf, out)?;
                return Ok(true);
            }
        }
        match available.iter().position(|&b| b == b'\n') {
            Some(nl_pos) => {
                let take = nl_pos + 1;
                if buf.len() + take > max + 1 {
                    reader.consume(take);
                    return Err(LineError::TooLong);
                }
                buf.extend_from_slice(&available[..take]);
                reader.consume(take);
                // strip \r?\n
                if buf.ends_with(b"\n") {
                    buf.pop();
                }
                if buf.ends_with(b"\r") {
                    buf.pop();
                }
                push_decoded(&buf, out)?;
                return Ok(true);
            }
            None => {
                let n = available.len();
                if buf.len() + n > max {
                    reader.consume(n);
                    return Err(LineError::TooLong);
                }
                buf.extend_from_slice(available);
                reader.consume(n);
            }
        }
    }
}

fn push_decoded(buf: &[u8], out: &mut String) -> std::result::Result<(), LineError> {
    let s = std::str::from_utf8(buf).map_err(|_| {
        LineError::Io(std::io::Error::new(
            ErrorKind::InvalidData,
            "request line is not valid UTF-8",
        ))
    })?;
    out.push_str(s);
    Ok(())
}

fn extract_id(line: &str) -> serde_json::Value {
    serde_json::from_str::<serde_json::Value>(line)
        .ok()
        .and_then(|v| v.get("id").cloned())
        .unwrap_or(serde_json::Value::Null)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicI64, Ordering};

    use tempfile::TempDir;
    use tokio::task::JoinHandle;

    use super::*;
    use crate::client::mock::{MockClient, PollMeets, Serving};
    use crate::faults::stand_in::{Mood, Receiver, faults_to, once, report_panics_to};
    use crate::media_send::SendOutcomes;
    use crate::media_send::fixtures::{delivered, failed};

    #[test]
    fn extract_id_from_partial_request() {
        let v = extract_id(r#"{"id":"abc","cmd":"oops""#); // truncated
        assert!(v.is_null());
    }

    #[test]
    fn extract_id_from_well_formed_object() {
        let v = extract_id(r#"{"id":"abc","cmd":42}"#);
        assert_eq!(v, serde_json::json!("abc"));
    }

    #[test]
    fn extract_id_missing_returns_null() {
        let v = extract_id(r#"{"cmd":"whoami"}"#);
        assert!(v.is_null());
    }

    #[tokio::test]
    async fn read_line_bounded_returns_short_lines() {
        let data = b"hello\nworld\n";
        let mut reader = tokio::io::BufReader::new(&data[..]);
        let mut s = String::new();
        assert!(read_line_bounded(&mut reader, &mut s, 64).await.unwrap());
        assert_eq!(s, "hello");
        s.clear();
        assert!(read_line_bounded(&mut reader, &mut s, 64).await.unwrap());
        assert_eq!(s, "world");
        s.clear();
        assert!(!read_line_bounded(&mut reader, &mut s, 64).await.unwrap());
    }

    #[tokio::test]
    async fn read_line_bounded_rejects_oversized_line() {
        let mut data = vec![b'A'; 1024];
        data.push(b'\n');
        let mut reader = tokio::io::BufReader::new(&data[..]);
        let mut s = String::new();
        let err = read_line_bounded(&mut reader, &mut s, 128)
            .await
            .unwrap_err();
        assert!(matches!(err, LineError::TooLong));
    }

    #[tokio::test]
    async fn read_line_bounded_handles_partial_line_at_eof() {
        let data = b"no-newline";
        let mut reader = tokio::io::BufReader::new(&data[..]);
        let mut s = String::new();
        assert!(read_line_bounded(&mut reader, &mut s, 64).await.unwrap());
        assert_eq!(s, "no-newline");
    }

    #[tokio::test]
    async fn read_line_bounded_strips_crlf() {
        let data = b"hello\r\n";
        let mut reader = tokio::io::BufReader::new(&data[..]);
        let mut s = String::new();
        assert!(read_line_bounded(&mut reader, &mut s, 64).await.unwrap());
        assert_eq!(s, "hello");
    }

    #[tokio::test]
    async fn handle_connection_rejects_oversized_line_and_closes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("big.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let client = Arc::new(Mutex::new(MockClient::default()));
        let (subscriptions, _updates, _stop) = subscriptions();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, client, subscriptions, serve::Access::Full)
                .await
                .unwrap();
        });

        let stream = UnixStream::connect(&path).await.unwrap();
        let (read, mut write) = stream.into_split();

        // Read the single error-response line on a task — read_line returns
        // as soon as one `\n` arrives, so we don't depend on EOF timing.
        let reader = tokio::spawn(async move {
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                reader.read_line(&mut line),
            )
            .await;
            line
        });

        // Push 2 MiB of data without a newline — more than the 1 MiB cap.
        // Write errors are expected once the server closes the connection.
        let chunk = vec![b'A'; 64 * 1024];
        for _ in 0..32 {
            if write.write_all(&chunk).await.is_err() {
                break;
            }
        }
        drop(write); // signal end of write side

        let line = reader.await.unwrap();
        assert!(
            line.contains("exceeds") && line.contains("byte limit"),
            "expected oversized-line error response, got: {line:?}"
        );

        server.await.unwrap();
    }

    /// A connection's view of subscriptions, plus the two handles a test drives
    /// it with: the update channel TDLib would feed, and the shutdown switch.
    fn subscriptions() -> (
        Subscriptions,
        broadcast::Sender<Update>,
        watch::Sender<bool>,
    ) {
        let (updates, _) = broadcast::channel(16);
        let (stop, shutdown) = watch::channel(false);
        (Subscriptions::new(updates.clone(), shutdown), updates, stop)
    }

    fn edited(chat_id: i64, message_id: i64) -> Update {
        Update::MessageEdited(tdlib_rs::types::UpdateMessageEdited {
            chat_id,
            message_id,
            ..Default::default()
        })
    }

    fn unrelated() -> Update {
        Update::ConnectionState(tdlib_rs::types::UpdateConnectionState {
            state: tdlib_rs::enums::ConnectionState::Ready,
        })
    }

    fn edited_frame(chat_id: i64, message_id: i64) -> serde_json::Value {
        serde_json::json!({
            "event": "message_edited",
            "data": {"chat_id": chat_id, "message_id": message_id}
        })
    }

    /// Read the next line the subscriber receives, failing the test rather
    /// than hanging when none arrives.
    async fn next_frame<R: AsyncBufRead + Unpin>(lines: &mut R) -> serde_json::Value {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(5), lines.read_line(&mut line))
            .await
            .expect("a frame within 5s")
            .unwrap();
        assert!(n > 0, "the stream closed before a frame arrived");
        serde_json::from_str(&line).unwrap()
    }

    const NO_HEARTBEAT: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn a_subscription_forwards_events_and_skips_other_updates() {
        let (tx, rx) = broadcast::channel(16);
        let (_stop, shutdown) = watch::channel(false);
        let (server, client) = tokio::io::duplex(4096);
        let sub = tokio::spawn(async move {
            let (mut peer, mut write) = tokio::io::split(server);
            run_subscription(rx, &mut peer, &mut write, NO_HEARTBEAT, shutdown).await
        });

        tx.send(unrelated()).unwrap();
        tx.send(edited(1, 2 << 20)).unwrap();
        tx.send(edited(1, 3 << 20)).unwrap();
        let mut lines = BufReader::new(client);
        assert_eq!(next_frame(&mut lines).await, edited_frame(1, 2 << 20));
        assert_eq!(next_frame(&mut lines).await, edited_frame(1, 3 << 20));

        // The peer closes: the subscription ends, cleanly.
        drop(lines);
        tokio::time::timeout(Duration::from_secs(5), sub)
            .await
            .expect("the subscription ends when the peer closes")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_subscriber_that_fell_behind_is_told_how_much_it_missed() {
        let (tx, rx) = broadcast::channel(2);
        for id in 1..=5 {
            tx.send(edited(1, id)).unwrap();
        }
        let (_stop, shutdown) = watch::channel(false);
        let (server, client) = tokio::io::duplex(4096);
        tokio::spawn(async move {
            let (mut peer, mut write) = tokio::io::split(server);
            run_subscription(rx, &mut peer, &mut write, NO_HEARTBEAT, shutdown).await
        });

        let mut lines = BufReader::new(client);
        assert_eq!(
            next_frame(&mut lines).await,
            serde_json::json!({"event": "lagged", "data": {"skipped": 3}})
        );
        // What the channel still held follows the lag report.
        assert_eq!(next_frame(&mut lines).await, edited_frame(1, 4));
        assert_eq!(next_frame(&mut lines).await, edited_frame(1, 5));
    }

    #[tokio::test]
    async fn a_quiet_subscription_writes_heartbeats() {
        let (_tx, rx) = broadcast::channel(16);
        let (_stop, shutdown) = watch::channel(false);
        let (server, client) = tokio::io::duplex(4096);
        let every = Duration::from_millis(50);
        let started = tokio::time::Instant::now();
        tokio::spawn(async move {
            let (mut peer, mut write) = tokio::io::split(server);
            run_subscription(rx, &mut peer, &mut write, every, shutdown).await
        });

        let mut lines = BufReader::new(client);
        let heartbeat = serde_json::json!({"event": "heartbeat", "data": {}});
        assert_eq!(next_frame(&mut lines).await, heartbeat);
        // The first one waits a full interval: the ack already proved the
        // connection alive.
        assert!(started.elapsed() >= every);
        assert_eq!(next_frame(&mut lines).await, heartbeat);
    }

    /// A subscriber whose socket accepts nothing: every write fails as it would
    /// once the peer is gone.
    struct BrokenPipe;

    impl tokio::io::AsyncWrite for BrokenPipe {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::Error::from(ErrorKind::BrokenPipe)))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn a_failed_heartbeat_write_ends_the_subscription() {
        // The update channel stays open and the peer never closes its end, so
        // the only thing that can end this subscription is the heartbeat.
        let (_tx, rx) = broadcast::channel(16);
        let (_stop, shutdown) = watch::channel(false);
        let (server, _peer_still_open) = tokio::io::duplex(64);
        let (mut peer, _) = tokio::io::split(server);

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            run_subscription(
                rx,
                &mut peer,
                &mut BrokenPipe,
                Duration::from_millis(20),
                shutdown,
            ),
        )
        .await
        .expect("a failed heartbeat ends the subscription")
        .unwrap_err()
        .to_string();
        assert!(err.contains("heartbeat"), "{err}");
    }

    #[tokio::test]
    async fn shutdown_ends_a_subscription() {
        let (_tx, rx) = broadcast::channel(16);
        let (stop, shutdown) = watch::channel(false);
        let (server, _peer_still_open) = tokio::io::duplex(64);
        let sub = tokio::spawn(async move {
            let (mut peer, mut write) = tokio::io::split(server);
            run_subscription(rx, &mut peer, &mut write, NO_HEARTBEAT, shutdown).await
        });

        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), sub)
            .await
            .expect("shutdown ends the subscription")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn user_profiles_ring_beside_message_events_which_stay_as_they_were() {
        use crate::user_profile::fixtures::tdlib_user;

        let (tx, rx) = broadcast::channel(16);
        let (_stop, shutdown) = watch::channel(false);
        let (server, client) = tokio::io::duplex(4096);
        let sub = tokio::spawn(async move {
            let (mut peer, mut write) = tokio::io::split(server);
            run_subscription(rx, &mut peer, &mut write, NO_HEARTBEAT, shutdown).await
        });

        // A fictional user whose username changed, between two edits.
        let olga = tdlib_user(555_000_111, "Olga", "Marsh", Some(&["olga_m"]), "");
        tx.send(edited(-100, 2 << 20)).unwrap();
        tx.send(Update::User(tdlib_rs::types::UpdateUser { user: olga }))
            .unwrap();
        tx.send(edited(-100, 3 << 20)).unwrap();

        let mut lines = BufReader::new(client);
        assert_eq!(next_frame(&mut lines).await, edited_frame(-100, 2 << 20));
        assert_eq!(
            next_frame(&mut lines).await,
            serde_json::json!({"event": "user_profile", "data": {
                "id": 555_000_111,
                "first_name": "Olga",
                "last_name": "Marsh",
                "usernames": ["olga_m"],
            }})
        );
        assert_eq!(next_frame(&mut lines).await, edited_frame(-100, 3 << 20));

        drop(lines);
        tokio::time::timeout(Duration::from_secs(5), sub)
            .await
            .expect("the subscription ends when the peer closes")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn subscribe_acks_then_streams_events_without_the_client_lock() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("sub.sock");
        let listener = UnixListener::bind(&path).unwrap();

        let client = Arc::new(Mutex::new(MockClient::default()));
        // Held for the whole test: a subscription that took the lock would
        // never answer, and every read below would time out.
        let _held = client.lock().await;

        let (subscriptions, updates, _stop) = subscriptions();
        let server_client = client.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            handle_connection(stream, server_client, subscriptions, serve::Access::Full).await
        });

        let stream = UnixStream::connect(&path).await.unwrap();
        let (read, mut write) = stream.into_split();
        write
            .write_all(b"{\"id\":\"1\",\"cmd\":\"subscribe\",\"args\":{}}\n")
            .await
            .unwrap();
        let mut lines = BufReader::new(read);
        assert_eq!(
            next_frame(&mut lines).await,
            serde_json::json!({"id": "1", "ok": true, "result": {"subscribed": true}})
        );

        updates.send(unrelated()).unwrap();
        updates.send(edited(-100, 7 << 20)).unwrap();
        assert_eq!(next_frame(&mut lines).await, edited_frame(-100, 7 << 20));

        // Closing the peer's side ends the subscription and the connection.
        drop(write);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the subscription ends when the peer closes")
            .unwrap()
            .unwrap();
    }

    /// Send one request line on a connection of its own and read the answer.
    async fn ask(path: &Path, line: &str) -> serde_json::Value {
        let stream = UnixStream::connect(path).await.unwrap();
        let (read, mut write) = stream.into_split();
        write.write_all(line.as_bytes()).await.unwrap();
        write.write_all(b"\n").await.unwrap();
        next_frame(&mut BufReader::new(read)).await
    }

    #[tokio::test]
    async fn the_read_socket_refuses_what_changes_a_chat_and_the_full_one_takes_it() {
        let dir = TempDir::new().unwrap();
        let full = dir.path().join("full.sock");
        let read = dir.path().join("read.sock");
        let client = Arc::new(Mutex::new(MockClient {
            users: vec![crate::user_profile::UserProfile {
                id: 555_000_111,
                first_name: "Olga".to_string(),
                last_name: "Marsh".to_string(),
                usernames: vec![],
                phone_number: None,
            }],
            ..MockClient::default()
        }));
        let (subscriptions, _updates, _stop_subscriptions) = subscriptions();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(accept_until(
            UnixListener::bind(&full).unwrap(),
            Some(UnixListener::bind(&read).unwrap()),
            client.clone(),
            subscriptions,
            Faults::off(),
            async {
                let _ = stopped.await;
            },
        ));

        let send = r#"{"id":"s","cmd":"send","args":{"message":"hi","id":42}}"#;
        for line in [
            send,
            r#"{"id":"r","cmd":"react","args":{"chat":42,"message":1,"emoji":"👍"}}"#,
            r#"{"id":"m","cmd":"mark_read","args":{"id":42}}"#,
            r#"{"id":"u","cmd":"mark_unread","args":{"id":42}}"#,
            r#"{"id":"d","cmd":"delete_chat","args":{"id":42,"through":1}}"#,
            r#"{"id":"p","cmd":"report_chat","args":{"chat_id":42,"reason":"spam"}}"#,
            r#"{"id":"b","cmd":"block","args":{"sender_id":42,"block":true}}"#,
            r#"{"id":"l","cmd":"leave_chat","args":{"chat_id":-42}}"#,
        ] {
            let answer = ask(&read, line).await;
            assert_eq!(answer["ok"], false, "{answer}");
            assert!(
                answer["error"]
                    .as_str()
                    .unwrap()
                    .contains("read-only socket"),
                "{answer}"
            );
        }
        assert!(client.lock().await.sent.lock().unwrap().is_empty());

        // The reads it serves, the event stream among them.
        let chats = ask(&read, r#"{"id":"c","cmd":"chats","args":{}}"#).await;
        assert_eq!(chats["ok"], true, "{chats}");
        let user = ask(
            &read,
            r#"{"id":"w","cmd":"user","args":{"user_id":555000111}}"#,
        )
        .await;
        assert_eq!(user["result"]["first_name"], "Olga", "{user}");
        let subscribed = ask(&read, r#"{"id":"1","cmd":"subscribe","args":{}}"#).await;
        assert_eq!(subscribed["result"]["subscribed"], true, "{subscribed}");

        // The full socket takes the send the read socket refused.
        let sent = ask(&full, send).await;
        assert_eq!(sent["ok"], true, "{sent}");
        assert_eq!(client.lock().await.sent.lock().unwrap().len(), 1);

        stop.send(()).unwrap();
        let mut tasks = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("accepting stops once stop resolves")
            .unwrap();
        tasks.abort_all();
        assert!(
            UnixStream::connect(&read).await.is_err(),
            "the read listener is gone"
        );
    }

    /// `accept_until` on one socket at `path`, for the test itself to poll, and what stops it.
    fn accepting(
        path: &Path,
        client: &Arc<Mutex<MockClient>>,
    ) -> (
        impl Future<Output = JoinSet<()>>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (subscriptions, _, _) = subscriptions();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let accepting = accept_until(
            UnixListener::bind(path).unwrap(),
            None,
            client.clone(),
            subscriptions,
            Faults::off(),
            async {
                let _ = stopped.await;
            },
        );
        (accepting, stop)
    }

    /// Send one request and nothing after it, so that its connection ends once it is answered.
    async fn ask_last(path: &Path, line: &str) -> UnixStream {
        let mut stream = UnixStream::connect(path).await.unwrap();
        stream.write_all(line.as_bytes()).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        stream.shutdown().await.unwrap();
        stream
    }

    /// Read the answer to [`ask_last`], up to the end of the connection.
    async fn answered(mut stream: UnixStream) {
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.contains(r#""ok":true"#), "{answer}");
    }

    #[tokio::test]
    async fn no_finished_connection_is_kept_while_it_accepts() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tg.sock");
        let client = Arc::new(Mutex::new(MockClient::default()));
        let (accepting, stop) = accepting(&path, &client);
        tokio::pin!(accepting);

        let connections = async {
            for _ in 0..20 {
                answered(ask_last(&path, CHATS).await).await;
            }
        };
        tokio::select! {
            _ = &mut accepting => panic!("it stopped accepting"),
            served = tokio::time::timeout(LIMIT, connections) => served.expect("all are served"),
        }
        assert_eq!(
            Arc::strong_count(&client),
            2,
            "every task has finished: only the test and accept_until hold the client"
        );
        // Polled once more, it has met the end of the last one too.
        tokio::select! {
            biased;
            _ = &mut accepting => panic!("it stopped accepting"),
            () = std::future::ready(()) => {}
        }

        stop.send(()).unwrap();
        assert_eq!(accepting.await.len(), 0, "finished tasks were kept");
    }

    #[tokio::test]
    async fn a_connection_in_flight_at_stop_is_left_to_drain() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tg.sock");
        let client = Arc::new(Mutex::new(MockClient::default()));
        let (accepting, stop) = accepting(&path, &client);
        tokio::pin!(accepting);

        // Its request waits for the client when accepting stops.
        let held = client.lock().await;
        let stream = ask_last(&path, CHATS).await;
        tokio::select! {
            _ = &mut accepting => panic!("it stopped accepting"),
            () = until("it is accepted", || Arc::strong_count(&client) == 3) => {}
        }
        stop.send(()).unwrap();
        let mut tasks = accepting.await;
        assert_eq!(tasks.len(), 1);

        drop(held);
        let drained = tokio::time::timeout(LIMIT, tasks.join_next()).await;
        drained.expect("it finishes").unwrap().unwrap();
        answered(stream).await;
    }

    /// A client whose files are confirmed only by what a test notes, and the two
    /// handles a test does it with: how many files it was handed, whose
    /// messages' temporary ids are 1 to that, and where to note.
    fn uploading() -> (MockClient, Arc<AtomicI64>, Arc<SendOutcomes>) {
        let client = MockClient {
            uploads_wait: true,
            ..MockClient::default()
        };
        let (queued, outcomes) = (client.files_queued.clone(), client.send_outcomes.clone());
        (client, queued, outcomes)
    }

    /// Ask, on a connection of its own, to send the file `name` to chat 42.
    fn ask_to_send(path: &Path, dir: &TempDir, name: &str) -> JoinHandle<serde_json::Value> {
        let file = dir.path().join(name);
        std::fs::write(&file, b"bytes").unwrap();
        let request = serde_json::json!({"id": name, "cmd": "send", "args": {
            "message": "", "id": 42, "files": [{"path": file.to_string_lossy()}],
        }});
        let path = path.to_path_buf();
        tokio::spawn(async move { ask(&path, &request.to_string()).await })
    }

    #[tokio::test]
    async fn other_requests_are_answered_while_uploads_are_waited_for() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tg.sock");
        let (client, queued, outcomes) = uploading();
        let served = Served::start(client, path.clone(), &Faults::off());
        served.listening().await;

        let film = ask_to_send(&path, &dir, "film.mov");
        until("TDLib has the film", || queued.load(Ordering::SeqCst) == 1).await;
        let plan = ask_to_send(&path, &dir, "plan.pdf");
        until("TDLib has the plan", || queued.load(Ordering::SeqCst) == 2).await;

        // Each on a connection of its own, as Mycelium and Postmaster ask.
        let text = r#"{"id":"t","cmd":"send","args":{"message":"hi","id":42}}"#;
        for line in [CHATS, text, WHOAMI] {
            assert_eq!(ask(&path, line).await["ok"], true, "{line}");
        }
        assert!(!film.is_finished() && !plan.is_finished());

        // Each upload is answered with its own outcome, whichever ends first.
        outcomes.note(&failed(2, 42, "FILE_PARTS_INVALID"));
        let plan = plan.await.unwrap();
        assert_eq!(plan["id"], "plan.pdf");
        assert_eq!(plan["ok"], false, "{plan}");
        assert_eq!(plan["result"]["elements"]["failed"][0]["index"], 0);
        assert!(!film.is_finished());
        outcomes.note(&delivered(1, 900, 42));
        let film = film.await.unwrap();
        assert_eq!(film["id"], "film.mov");
        assert_eq!(film["result"]["message_id"], 900, "{film}");

        served.stop().await.unwrap();
    }

    #[tokio::test]
    async fn an_upload_in_flight_at_stop_is_answered_as_unknown_and_holds_nothing_up() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tg.sock");
        let receiver = Receiver::start(Mood::Answers).await;
        let faults = faults_to(&receiver, dir.path());
        let (client, queued, _outcomes) = uploading();
        let shutdowns = client.serving.shutdowns.clone();
        let served = Served::start(client, path.clone(), &faults);
        served.listening().await;
        let film = ask_to_send(&path, &dir, "film.mov");
        until("TDLib has it", || queued.load(Ordering::SeqCst) == 1).await;

        let stopped = tokio::time::Instant::now();
        served.stop().await.unwrap();
        assert!(stopped.elapsed() < Duration::from_secs(SHUTDOWN_DRAIN_SECS));
        assert_eq!(
            film.await.unwrap(),
            serde_json::json!({"id": "film.mov", "ok": false,
                "error": "send: 1 of 1 file(s) were still uploading when tg was stopped; still unconfirmed and may yet be delivered — check the chat before resending: files[0] ('film.mov')",
                "result": {"chat_id": 42, "elements": {"unconfirmed": [0]}},
            })
        );
        assert_eq!(shutdowns.load(Ordering::SeqCst), 1, "TDLib is closed");
        assert_eq!(receiver.faults(), []);
    }

    #[tokio::test]
    async fn an_upload_begun_while_it_stops_is_answered_at_once() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tg.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let (client, ..) = uploading();
        let (subscriptions, _updates, stop) = subscriptions();
        stop.send_replace(true);
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let client = Arc::new(Mutex::new(client));
            handle_connection(stream, client, subscriptions, serve::Access::Full).await
        });

        let asked = tokio::time::Instant::now();
        let film = ask_to_send(&path, &dir, "film.mov").await.unwrap();
        assert_eq!(film["result"]["elements"]["unconfirmed"][0], 0, "{film}");
        assert!(asked.elapsed() < Duration::from_secs(UPLOAD_GRACE_SECS));
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_upload_that_ends_as_it_stops_is_answered_as_delivered() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("tg.sock");
        let (client, queued, outcomes) = uploading();
        let served = Served::start(client, path.clone(), &Faults::off());
        served.listening().await;
        let plan = ask_to_send(&path, &dir, "plan.pdf");
        until("TDLib has it", || queued.load(Ordering::SeqCst) == 1).await;

        let stopping = tokio::spawn(served.stop());
        tokio::time::timeout(LIMIT, async {
            while UnixStream::connect(&path).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("it takes no more connections");
        outcomes.note(&delivered(1, 900, 42));
        assert_eq!(plan.await.unwrap()["result"]["message_id"], 900);
        stopping.await.unwrap().unwrap();
    }

    /// What must never be in a fault, in every error and panic the paths below meet: a message's
    /// text, a name, a phone number and a chat's id. All fictional.
    const MARKS: [&str; 4] = [
        "meet me at the mill",
        "Olga Marsh",
        "15555550147",
        "1234500777",
    ];
    const MARKED: &str = "Olga Marsh (+15555550147) in -1001234500777: meet me at the mill";

    fn marked_refusal() -> TgError {
        refusal(400, MARKED)
    }

    fn refusal(code: i32, message: &str) -> TgError {
        TgError::from(tdlib_rs::types::Error {
            code,
            message: message.to_string(),
        })
    }

    const LIMIT: Duration = Duration::from_secs(10);

    /// `tg serve` on a mocked client, its faults going to a stand-in receiver.
    struct Served {
        path: PathBuf,
        stop: tokio::sync::oneshot::Sender<()>,
        task: JoinHandle<Result<()>>,
        faults: Faults,
    }

    impl Served {
        /// Start it with its socket at `path`, polling at once when the client has anything for
        /// the poll.
        fn start(client: MockClient, path: PathBuf, faults: &Faults) -> Self {
            let polls = !matches!(client.serving.poll, PollMeets::NoChat);
            let setup = Setup {
                path: path.clone(),
                read_path: None,
                poll: polls.then(|| reaction_poll::Timing {
                    start_delay: Duration::ZERO,
                    tick: Duration::from_millis(20),
                    pace: Duration::ZERO,
                    ..Default::default()
                }),
                files_max_mib: Some(1024),
            };
            let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
            let reporting = faults.clone();
            let task = tokio::spawn(async move {
                let stop = || {
                    Ok(async {
                        let _ = stopped.await;
                    })
                };
                serve_until(client, setup, stop, &reporting).await
            });
            Self {
                path,
                stop,
                task,
                faults: faults.clone(),
            }
        }

        /// Wait until it answers at its socket.
        async fn listening(&self) {
            tokio::time::timeout(LIMIT, async {
                while UnixStream::connect(&self.path).await.is_err() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("tg serve listens");
        }

        /// Let it end by itself, as it does when it cannot start, and its faults go out.
        async fn end(self) -> Result<()> {
            let ended = tokio::time::timeout(LIMIT, self.task).await;
            self.faults.finish(LIMIT).await;
            ended.expect("tg serve ends").unwrap()
        }

        /// Stop it as a signal would, and let its faults go out.
        async fn stop(self) -> Result<()> {
            let Self {
                path,
                stop,
                task,
                faults,
            } = self;
            stop.send(()).unwrap();
            let (stop, _) = tokio::sync::oneshot::channel();
            Self {
                path,
                stop,
                task,
                faults,
            }
            .end()
            .await
        }
    }

    /// A `tg serve` that could not start: the error it ended with, how often it shut its client
    /// down, and what it reported.
    struct Unstarted {
        error: TgError,
        shutdowns: usize,
        reported: Vec<(String, String, u64)>,
    }

    impl Unstarted {
        async fn of(
            client: MockClient,
            path: &Path,
            read_path: &Path,
            stop: impl FnOnce() -> Result<std::future::Pending<()>>,
        ) -> Self {
            let kept = TempDir::new().unwrap();
            let receiver = Receiver::start(Mood::Answers).await;
            let faults = faults_to(&receiver, kept.path());
            let shutdowns = client.serving.shutdowns.clone();
            let setup = Setup {
                path: path.to_path_buf(),
                read_path: Some(read_path.to_path_buf()),
                poll: None,
                files_max_mib: None,
            };
            let served = tokio::time::timeout(LIMIT, serve_until(client, setup, stop, &faults));
            let error = served.await.expect("tg serve ends").unwrap_err();
            faults.finish(LIMIT).await;
            Self {
                error,
                shutdowns: shutdowns.load(Ordering::SeqCst),
                reported: receiver.faults(),
            }
        }
    }

    fn never_stops() -> Result<std::future::Pending<()>> {
        Ok(std::future::pending())
    }

    /// Serve on `client` until it listens, stop it, and give back what it reported.
    async fn served(client: MockClient) -> Vec<(String, String, u64)> {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Answers).await;
        let faults = faults_to(&receiver, dir.path());
        let served = Served::start(client, dir.path().join("tg.sock"), &faults);
        served.listening().await;
        served.stop().await.unwrap();
        receiver.faults()
    }

    #[tokio::test]
    async fn tdlib_is_given_the_limit_on_its_files_once_before_anything_is_served() {
        let client = MockClient::default();
        let limits = client.serving.files_limits.clone();
        assert_eq!(served(client).await, []);
        assert_eq!(*limits.lock().unwrap(), [Some(1024)]);
    }

    #[tokio::test]
    async fn a_limit_tdlib_refuses_is_reported_and_messages_go_on() {
        let mut client = MockClient::default();
        client.serving.limit_error = Some(marked_refusal);
        assert_eq!(served(client).await, [once("tdlib.files", "TdLib.400")]);
    }

    #[tokio::test]
    async fn a_start_that_fails_shuts_the_client_down() {
        let dir = TempDir::new().unwrap();
        let (full, read) = (dir.path().join("tg.sock"), dir.path().join("read.sock"));
        let mut client = MockClient::default();
        client.serving.start_error = Some(marked_refusal);

        let ended = Unstarted::of(client, &full, &read, never_stops).await;
        assert_eq!(ended.error.to_string(), marked_refusal().to_string());
        assert_eq!(ended.shutdowns, 1);
        assert_eq!(ended.reported, [once("tdlib.start", "TdLib.400")]);
    }

    #[tokio::test]
    async fn a_socket_that_cannot_be_bound_shuts_the_client_down() {
        let dir = TempDir::new().unwrap();
        let short = dir.path().join("tg.sock");
        // No socket can have a path this long.
        let long = dir.path().join("x".repeat(120));
        for (full, read) in [(&long, &short), (&short, &long)] {
            let ended = Unstarted::of(MockClient::default(), full, read, never_stops).await;
            assert!(
                matches!(&ended.error, TgError::Io(e) if e.kind() == ErrorKind::InvalidInput),
                "{}",
                ended.error
            );
            assert_eq!(ended.shutdowns, 1);
            assert_eq!(ended.reported, [once("socket.bind", "Io.InvalidInput")]);
            assert!(!short.exists(), "both sockets or neither");
        }
    }

    #[tokio::test]
    async fn signal_handlers_that_fail_shut_the_client_down_and_leave_no_socket() {
        let dir = TempDir::new().unwrap();
        let (full, read) = (dir.path().join("tg.sock"), dir.path().join("read.sock"));
        let stop = || {
            assert!(full.exists() && read.exists(), "called once both are bound");
            Err(marked_refusal())
        };

        let ended = Unstarted::of(MockClient::default(), &full, &read, stop).await;
        assert_eq!(ended.error.to_string(), marked_refusal().to_string());
        assert_eq!(ended.shutdowns, 1);
        assert_eq!(ended.reported, []);
        assert!(!full.exists() && !read.exists());
    }

    #[tokio::test]
    async fn a_socket_that_cannot_be_prepared_ends_it_before_the_client_starts() {
        let dir = TempDir::new().unwrap();
        let (full, read) = (dir.path().join("a file"), dir.path().join("read.sock"));
        std::fs::write(&full, "somebody else's").unwrap();
        let mut client = MockClient::default();
        client.serving.start_error = Some(marked_refusal);

        let ended = Unstarted::of(client, &full, &read, never_stops).await;
        let error = ended.error.to_string();
        assert!(error.contains("is not a socket"), "{error}");
        assert_eq!(ended.shutdowns, 0);
        assert_eq!(ended.reported, [once("socket.prepare", "Other")]);
        assert_eq!(std::fs::read(&full).unwrap(), b"somebody else's");
    }

    fn polling(poll: PollMeets) -> MockClient {
        MockClient {
            serving: Serving {
                poll,
                ..Serving::default()
            },
            ..MockClient::default()
        }
    }

    async fn until(what: &str, holds: impl Fn() -> bool) {
        tokio::time::timeout(LIMIT, async {
            while !holds() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("within {LIMIT:?}: {what}"));
    }

    /// Serve until the poll has met `poll`, and stop: a poll of a chat, once begun, goes through.
    async fn serve_a_poll(poll: PollMeets, path: PathBuf, faults: &Faults) {
        let client = polling(poll);
        let listed = client.serving.listed.clone();
        let opened = client.serving.opened.clone();
        let served = Served::start(client, path, faults);
        served.listening().await;
        let met = move || match poll {
            PollMeets::NoChat => true,
            PollMeets::Panic(_) => listed.load(Ordering::SeqCst) > 0,
            // A round after a round.
            PollMeets::NoList(_) => listed.load(Ordering::SeqCst) > 1,
            _ => opened.load(Ordering::SeqCst) > 0,
        };
        until("the poll has met it", met).await;
        served.stop().await.unwrap();
    }

    fn authorization(state: AuthorizationState) -> Update {
        Update::AuthorizationState(tdlib_rs::types::UpdateAuthorizationState {
            authorization_state: state,
        })
    }

    const WHOAMI: &str = r#"{"id":"w","cmd":"whoami","args":{}}"#;
    const CHATS: &str = r#"{"id":"c","cmd":"chats","args":{}}"#;

    /// Ask for something whose answer is a panic: the connection ends without one.
    async fn ask_and_break(path: &Path, line: &str) {
        let mut stream = UnixStream::connect(path).await.unwrap();
        stream.write_all(line.as_bytes()).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        let mut answer = String::new();
        let read = tokio::time::timeout(LIMIT, stream.read_to_string(&mut answer)).await;
        assert!(matches!(read, Ok(Ok(0)) | Ok(Err(_))), "{answer}");
    }

    /// Drive every path that reports, each error and panic on it carrying [`MARKED`]. Returns
    /// once all of it has been sent.
    async fn fail_in_every_way(dir: &TempDir, faults: &Faults) {
        let _panics = report_panics_to(faults).await;
        let at = |name: &str| dir.path().join(name);

        // What keeps it from starting: a file where the socket goes, a path no socket can have,
        // and TDLib.
        std::fs::write(at("a file"), MARKED).unwrap();
        for path in [at("a file"), at(&format!("{MARKED} {}", "x".repeat(120)))] {
            let served = Served::start(MockClient::default(), path, faults);
            assert!(served.end().await.is_err());
        }
        let mut client = MockClient::default();
        client.serving.start_error = Some(marked_refusal);
        let served = Served::start(client, at("start.sock"), faults);
        assert!(served.end().await.is_err());

        // What stops the poll, or leaves a chat open.
        for (name, poll) in [
            ("read.sock", PollMeets::ARead),
            ("state.sock", PollMeets::NoState(marked_refusal)),
            ("panic.sock", PollMeets::Panic(MARKED)),
            ("close.sock", PollMeets::NoClose(marked_refusal)),
        ] {
            serve_a_poll(poll, at(name), faults).await;
        }

        // TDLib that did not finish its sync, a request that panics, and TDLib closing, with and
        // without having logged out.
        for (name, log_out) in [("out.sock", true), ("closed.sock", false)] {
            let mut client = MockClient {
                get_me_panics: Some(MARKED.to_string()),
                ..MockClient::default()
            };
            client.serving.synced = Synced::TimedOut { online: true };
            let tdlib = client.serving.updates.clone();
            let served = Served::start(client, at(name), faults);
            served.listening().await;
            ask_and_break(&served.path, WHOAMI).await;
            // Without a receiver of faults nobody listens to these, and a send says so.
            if log_out {
                let _ = tdlib.send(authorization(AuthorizationState::LoggingOut));
            }
            let _ = tdlib.send(authorization(AuthorizationState::Closed));
            until("TDLib's updates are read", || tdlib.is_empty()).await;
            served.stop().await.unwrap();
        }

        // What no mocked client can bring about: an accept that fails, a client still held, and a
        // panic in no task, as in TDLib's receive loop.
        not_accepted(&std::io::Error::other(MARKED), faults);
        let held = Arc::new(Mutex::new(MARKED));
        let _by_a_task = held.clone();
        assert!(reclaim(held, faults).is_err());
        std::thread::spawn(|| panic!("{MARKED}"))
            .join()
            .unwrap_err();
        faults.finish(LIMIT).await;
    }

    #[tokio::test]
    async fn everything_that_fails_is_reported_and_no_report_holds_a_text_of_anybodys() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Answers).await;
        fail_in_every_way(&dir, &faults_to(&receiver, dir.path())).await;

        // Each once, but for what the last two servers did alike, whose repeats were counted.
        let mut seen = receiver.faults();
        seen.sort();
        seen.dedup();
        assert_eq!(
            seen,
            [
                once("connection.panic", "Panic"),
                once("reaction-poll.close", "TdLib.400"),
                once("reaction-poll.panic", "Panic"),
                once("reaction-poll.stop", "Dropped"),
                once("reaction-poll.stop", "Unverified"),
                once("serve.panic", "Panic"),
                once("socket.accept", "Io.Other"),
                once("socket.bind", "Io.InvalidInput"),
                once("socket.prepare", "Other"),
                once("tdlib.close", "Closed"),
                once("tdlib.close", "LoggedOut"),
                once("tdlib.reclaim", "StillHeld"),
                once("tdlib.start", "TdLib.400"),
                once("tdlib.sync", "TimedOut"),
            ]
        );
        let raw = receiver.raw();
        for mark in MARKS {
            assert!(!raw.contains(mark), "{mark} was sent: {raw}");
        }
        // Nor where a fault is from on the machine that built it.
        assert!(!raw.contains(env!("CARGO_MANIFEST_DIR")) && !raw.contains(".rs"));
        assert!(raw.contains("panicked in client, line "), "{raw}");
    }

    #[tokio::test]
    async fn without_a_receiver_everything_fails_as_before_and_nothing_is_kept() {
        let dir = TempDir::new().unwrap();
        fail_in_every_way(&dir, &Faults::off()).await;
        assert!(!dir.path().join("faults").exists());
    }

    #[tokio::test]
    async fn what_is_expected_is_not_reported() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Answers).await;
        let faults = faults_to(&receiver, dir.path());

        // No network at the start; clients that go away mid-request, or send what is none; and
        // the shutdown, in which TDLib closes.
        for synced in [Synced::TimedOut { online: false }, Synced::Interrupted] {
            let mut client = MockClient::default();
            client.serving.synced = synced;
            let served = Served::start(client, dir.path().join("tg.sock"), &faults);
            served.listening().await;
            for said in [
                &b"{\"id\":"[..],
                b"\xff\n",
                b"no request\n",
                CHATS.as_bytes(),
            ] {
                let mut stream = UnixStream::connect(&served.path).await.unwrap();
                stream.write_all(said).await.unwrap();
            }
            assert_eq!(ask(&served.path, CHATS).await["ok"], true);
            served.stop().await.unwrap();
        }

        // Telegram asking for patience, a round after a round; a chat that is gone when it is to
        // be closed, and one Telegram asks for patience over.
        for (name, poll) in [
            (
                "list.sock",
                PollMeets::NoList(|| refusal(429, "Too Many Requests: retry after 5")),
            ),
            (
                "gone.sock",
                PollMeets::NoClose(|| refusal(400, "Chat not found")),
            ),
            (
                "patience.sock",
                PollMeets::NoClose(|| refusal(429, "Too Many Requests: retry after 5")),
            ),
        ] {
            serve_a_poll(poll, dir.path().join(name), &faults).await;
        }
        not_accepted(&ErrorKind::ConnectionAborted.into(), &faults);

        faults.finish(LIMIT).await;
        assert_eq!(receiver.asked(), 0);
        assert!(!dir.path().join("faults").exists());
    }

    #[tokio::test]
    async fn a_panic_is_reported_as_it_happens_and_serve_goes_on() {
        let dir = TempDir::new().unwrap();
        let receiver = Receiver::start(Mood::Answers).await;
        let faults = faults_to(&receiver, dir.path());
        let _panics = report_panics_to(&faults).await;
        let client = MockClient {
            get_me_panics: Some(MARKED.to_string()),
            ..polling(PollMeets::Panic(MARKED))
        };
        let served = Served::start(client, dir.path().join("tg.sock"), &faults);
        receiver.until(1).await;
        assert_eq!(receiver.faults(), [once("reaction-poll.panic", "Panic")]);

        served.listening().await;
        ask_and_break(&served.path, WHOAMI).await;
        receiver.until(2).await;
        assert_eq!(receiver.faults()[1..], [once("connection.panic", "Panic")]);
        assert_eq!(ask(&served.path, CHATS).await["ok"], true);
        assert!(!served.task.is_finished());
        served.stop().await.unwrap();
        assert_eq!(receiver.asked(), 2, "shutdown reports neither again");
    }

    #[tokio::test]
    async fn a_receiver_that_is_down_or_slow_slows_no_request() {
        for mood in [Mood::Silent, Mood::Full, Mood::Down] {
            let dir = TempDir::new().unwrap();
            let receiver = Receiver::start(mood).await;
            let faults = faults_to(&receiver, dir.path());
            let mut client = MockClient::default();
            client.serving.synced = Synced::TimedOut { online: true };
            let served = Served::start(client, dir.path().join("tg.sock"), &faults);
            served.listening().await;
            if mood != Mood::Down {
                until("the fault is on its way", || receiver.asked() > 0).await;
            }

            let started = tokio::time::Instant::now();
            for _ in 0..20 {
                assert_eq!(ask(&served.path, CHATS).await["ok"], true);
            }
            assert!(started.elapsed() < Duration::from_secs(1), "{mood:?}");

            // It is kept, and goes with the next start.
            served.stop.send(()).unwrap();
            tokio::time::timeout(LIMIT, served.task)
                .await
                .expect("tg serve ends")
                .unwrap()
                .unwrap();
            let answering = Receiver::start(Mood::Answers).await;
            let next = faults_to(&answering, dir.path());
            next.finish(LIMIT).await;
            assert_eq!(answering.faults(), [once("tdlib.sync", "TimedOut")]);
        }
    }
}
