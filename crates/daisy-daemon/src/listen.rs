//! `daisy-daemon listen`: a dormant owner of the launcher's pipes, so a game started outside Daisy (Steam, a desktop
//! shortcut, a `steam://` link) finds them already up. Its first stage then talks to us directly and skips
//! `UbisoftGameLauncher.exe`, `upc.exe` and its own relaunch (~8 s on Siege).
//!
//! Dormant, it holds the four game pipes and a small control pipe, each blocked in an overlapped `ConnectNamedPipe`
//! (IOCP), and nothing else: no session state, no network, no timers, no file I/O, no `daisy-app`, no in-game overlay
//! pipe (a session binds that one, and `daisy-app`'s control pipe, as it starts). The first game
//! connection is read just far enough to learn the product id, then a [`SessionFactory`] builds a whole game session
//! ([`SessionParts`]: the pipe state, sign-in, friends, the overlay). That session serves every connection for its
//! product until the game has been gone for [`ListenConfig::grace`], and is then torn down completely: its
//! connections closed, `daisy-app` asked to quit (killed after its grace, and by its kill-on-close job in any case),
//! its tasks aborted and its state dropped, back to the dormant baseline.
//!
//! Nothing transient ends the listener: pipe instances that can't be created, a control-pipe server that dies, or
//! game pipes another process still holds are all retried forever with capped back-off, the control pipe answering
//! all the while.
//!
//! Control pipe ([`ctl_pipe_name`], current user only, local only): one line in, one line out.
//!
//! | request | reply |
//! |---|---|
//! | `stop` | `ok` and the listener ends; during a game: `ok stopping after session` (it ends once the game is gone) |
//! | `stop now` | `ok`, then the listener ends at once (a game session is torn down first) |
//! | `pause <pid>` | `ok paused` once the game pipes are closed (for `daisy-daemon run`); they come back when every pausing process has exited, or on `resume`. Pre-empts an unclaimed `prewarm`; `busy …` during a game |
//! | `resume [<pid>]` | `ok`: ends the pause (with a pid: that process's share of it) |
//! | `prewarm <product_id> [<account>]` | `ok` and a session signs in now; torn down if no game connects within [`ListenConfig::prewarm_timeout`]. `busy …` unless dormant |
//! | `status` | `dormant`, `active <product_id>` or `paused [<pid>,…]` |

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use prost::Message;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, ReadBuf};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{AbortHandle, JoinSet};

use crate::handler::AppState;
use crate::launch_gate::PidWatch;
use crate::lifecycle::{self, ExitReason};
use crate::overlay_spawn::{self, OverlayLauncher, SuperviseOptions};
use crate::pipes::{self, Kind, PipeNames};
use crate::proto::{ApiProcessIn, GameStartIn, IpcReq, SIEGE_PRODUCT_ID};

/// The named mutex that keeps one listener per Windows session.
pub const LISTEN_MUTEX: &str = r"Local\DaisyDaemonListen";

/// The listener's control pipe in Windows session `sid` (pipe names are machine-wide; the mutex is per session).
pub fn ctl_pipe_name(sid: u32) -> String {
    format!(r"\\.\pipe\daisy-listen-ctl-{sid}")
}

/// Hold [`LISTEN_MUTEX`] for as long as the handle lives; `None` if another listener has it.
pub fn claim_instance() -> io::Result<Option<std::os::windows::io::OwnedHandle>> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;
    let name: Vec<u16> = LISTEN_MUTEX.encode_utf16().chain([0]).collect();
    // SAFETY: valid NUL-terminated name, default security; checked for null, then owned (closed once).
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        let exists = GetLastError() == ERROR_ALREADY_EXISTS;
        let h = std::os::windows::io::OwnedHandle::from_raw_handle(h);
        Ok((!exists).then_some(h))
    }
}

/// Whether a listener whose `status` reply is `status` serves `product_id`'s game: dormant (it will), or already
/// serving that product. Launcher-mode `upc.exe` then has nothing to do.
pub fn serves_product(status: &str, product_id: u32) -> bool {
    match status.split_once(' ') {
        _ if status == "dormant" => true,
        Some(("active", p)) => p.trim().parse::<u32>() == Ok(product_id),
        _ => false,
    }
}

/// Timing and names for [`listen`].
#[derive(Clone, Debug)]
pub struct ListenConfig {
    /// The game pipes, plus `control` for `daisy-app` (only bound during a game session).
    pub pipes: PipeNames,
    /// [`ctl_pipe_name`].
    pub ctl_pipe: String,
    /// A session ends this long after its game's last connection closed (Siege goes ~27 s between stages).
    pub grace: Duration,
    /// A session opened by a game ends if no game connection is ever counted within this.
    pub startup_timeout: Duration,
    /// A `prewarm` session ends if no game connects within this.
    pub prewarm_timeout: Duration,
    /// How long a new connection may take to send its first request (which names the product).
    pub peek_timeout: Duration,
    /// How often an active session checks whether its game is gone (never while dormant).
    pub poll: Duration,
    /// The longest wait between retries of something that must not give up (pipe instances, taking the game pipes
    /// back after a pause).
    pub retry_cap: Duration,
    /// How long a control client may take to send its request.
    pub ctl_read_timeout: Duration,
    pub overlay: SuperviseOptions,
}

impl ListenConfig {
    pub fn new(pipes: PipeNames, ctl_pipe: String) -> Self {
        Self {
            pipes,
            ctl_pipe,
            grace: lifecycle::DEFAULT_GRACE,
            startup_timeout: Duration::from_secs(120),
            prewarm_timeout: Duration::from_secs(20),
            peek_timeout: Duration::from_secs(10),
            poll: Duration::from_secs(1),
            retry_cap: Duration::from_secs(5),
            ctl_read_timeout: Duration::from_secs(5),
            overlay: SuperviseOptions::default(),
        }
    }
}

/// What opened a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    /// `game_start` (the `UbisoftGameLauncher.exe` path; it may carry a Steam ticket).
    GameStart,
    /// The game itself (`uplay_ipc`, `uplay_api_process` or `uplay_aux`): it found the pipes up.
    Game,
    /// `prewarm`: no game yet.
    Prewarm,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRequest {
    pub product_id: u32,
    /// The account `prewarm` named; `None`: the factory's choice (the default stored account).
    pub account: Option<String>,
    pub trigger: Trigger,
}

/// One game session's own things, all dropped at teardown.
pub struct SessionParts {
    pub state: Arc<AppState>,
    /// Its background work (sign-in, friends…): aborted at teardown.
    pub tasks: JoinSet<()>,
    /// Starts `daisy-app` while the game runs; `None`: no overlay.
    pub overlay: Option<Arc<dyn OverlayLauncher>>,
}

/// Builds a game session; called on the runtime (it may spawn into [`SessionParts::tasks`]). Never blocks.
pub trait SessionFactory: Send + Sync {
    fn start(&self, req: &SessionRequest) -> SessionParts;
}

/// Why [`listen`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenExit {
    /// A `stop` request (after the game session, if one was running).
    Stopped,
    /// The `--watch-pid` process exited (after the game session, if one was running).
    WatchedProcessExited,
}

/// Capped exponential back-off for something retried forever. Logs are thinned out (the 1st, 2nd, 4th, 8th… failure,
/// then every 60th) so a pipe stuck for days can't fill the log.
struct Backoff {
    delay: Duration,
    cap: Duration,
    attempt: u32,
}

impl Backoff {
    fn new(cap: Duration) -> Self {
        Self { delay: Duration::from_millis(50).min(cap), cap, attempt: 0 }
    }

    /// The wait before the next try, and whether this failure is worth a log line.
    fn next(&mut self) -> (Duration, bool) {
        self.attempt = self.attempt.saturating_add(1);
        let wait = self.delay;
        self.delay = (self.delay * 2).min(self.cap);
        (wait, self.attempt.is_power_of_two() || self.attempt.is_multiple_of(60))
    }
}

/// `create()` until it works (a transient failure must never take a pipe down for good).
async fn create_forever(path: &str, create: impl Fn() -> io::Result<NamedPipeServer>, cap: Duration) -> NamedPipeServer {
    let mut backoff = Backoff::new(cap);
    loop {
        match create() {
            Ok(s) => return s,
            Err(e) => {
                let (wait, log) = backoff.next();
                if log {
                    tracing::warn!(pipe = %path, error = %e, attempt = backoff.attempt, retry_in_ms = wait.as_millis() as u64, "listen: cannot create a pipe instance; retrying");
                }
                tokio::time::sleep(wait).await;
            }
        }
    }
}

// ───────────────────────────── control pipe ─────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CtlCommand {
    /// End the listener; during a game session, once the game is gone.
    Stop,
    /// End the listener at once, tearing down a running game session.
    StopNow,
    Pause { pid: u32 },
    /// End the pause; with a pid, only that process's share of it.
    Resume { pid: Option<u32> },
    Prewarm { product_id: u32, account: Option<String> },
    Status,
}

impl CtlCommand {
    pub fn parse(line: &str) -> Result<Self, String> {
        let line = line.trim();
        let (verb, rest) = line.split_once(char::is_whitespace).map_or((line, ""), |(v, r)| (v, r.trim()));
        let number = |what: &str, v: &str| v.parse::<u32>().map_err(|_| format!("{what}: {v:?} is not a number"));
        match verb {
            "stop" if rest.is_empty() => Ok(Self::Stop),
            "stop" if rest == "now" => Ok(Self::StopNow),
            "resume" if rest.is_empty() => Ok(Self::Resume { pid: None }),
            "resume" => Ok(Self::Resume { pid: Some(number("resume", rest)?) }),
            "status" if rest.is_empty() => Ok(Self::Status),
            "pause" => Ok(Self::Pause { pid: number("pause", rest)? }),
            "prewarm" => {
                let (product, account) = rest.split_once(char::is_whitespace).map_or((rest, ""), |(p, a)| (p, a.trim()));
                let product_id = number("prewarm", product)?;
                Ok(Self::Prewarm { product_id, account: (!account.is_empty()).then(|| account.to_string()) })
            }
            _ => Err(format!("unknown request {line:?}")),
        }
    }

    pub fn to_line(&self) -> String {
        match self {
            Self::Stop => "stop".into(),
            Self::StopNow => "stop now".into(),
            Self::Pause { pid } => format!("pause {pid}"),
            Self::Resume { pid: None } => "resume".into(),
            Self::Resume { pid: Some(pid) } => format!("resume {pid}"),
            Self::Prewarm { product_id, account: None } => format!("prewarm {product_id}"),
            Self::Prewarm { product_id, account: Some(a) } => format!("prewarm {product_id} {a}"),
            Self::Status => "status".into(),
        }
    }
}

/// Send `cmd` to the listener at `path` and return its reply; `Ok(None)` if no listener is running.
///
/// The listener answers every request it reads, so a connection closed with no answer means it was going away (or
/// its control server restarting) as we connected: ask again until the pipe is gone (`Ok(None)`) or a new instance
/// answers. Repeating a request the listener did act on is harmless: stop, pause and resume are idempotent, and a
/// second prewarm is answered `busy` without starting anything.
pub async fn send_ctl(path: &str, cmd: &CtlCommand, limit: Duration) -> io::Result<Option<String>> {
    const ERROR_PIPE_BUSY: i32 = 231;
    const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        let mut client = loop {
            match ClientOptions::new().open(path) {
                Ok(c) => break c,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e),
            }
        };
        let exchange = async {
            client.write_all(format!("{}\n", cmd.to_line()).as_bytes()).await?;
            client.flush().await?;
            let mut line = String::new();
            let n = BufReader::new(&mut client).read_line(&mut line).await?;
            io::Result::Ok((n > 0).then(|| line.trim().to_string()))
        };
        match tokio::time::timeout_at(deadline, exchange).await {
            Ok(Ok(Some(reply))) => return Ok(Some(reply)),
            // Closed with no answer (ERROR_NO_DATA and ERROR_BROKEN_PIPE are `BrokenPipe`): ask again.
            Ok(Ok(None)) => {}
            Ok(Err(e)) if e.kind() == io::ErrorKind::BrokenPipe || e.raw_os_error() == Some(ERROR_PIPE_NOT_CONNECTED) => {}
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(io::Error::new(io::ErrorKind::TimedOut, "the listener did not answer")),
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "the listener kept closing the control pipe without answering"));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// A control request and where its reply goes.
struct Ctl {
    cmd: CtlCommand,
    reply: oneshot::Sender<String>,
}

/// Security for the control pipe: full access for the current user and SYSTEM only (remote clients are rejected
/// by the pipe itself).
struct PipeSecurity(*mut std::ffi::c_void);

// SAFETY: an immutable, self-relative security descriptor; only read by `CreateNamedPipeW`.
unsafe impl Send for PipeSecurity {}
unsafe impl Sync for PipeSecurity {}

impl PipeSecurity {
    fn current_user() -> io::Result<Self> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW};
        use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        // SAFETY: every out-pointer is checked; the token handle and both LocalAlloc'd buffers are freed once.
        unsafe {
            let mut token = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let token = <std::os::windows::io::OwnedHandle as std::os::windows::io::FromRawHandle>::from_raw_handle(token);
            let raw = std::os::windows::io::AsRawHandle::as_raw_handle(&token);
            let mut len = 0u32;
            GetTokenInformation(raw, TokenUser, std::ptr::null_mut(), 0, &mut len);
            // u64-aligned buffer for TOKEN_USER.
            let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
            if GetTokenInformation(raw, TokenUser, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len) == 0 {
                return Err(io::Error::last_os_error());
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut sid_str = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut sid_str) == 0 {
                return Err(io::Error::last_os_error());
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(sid_str, (0..).take_while(|&i| *sid_str.add(i) != 0).count()));
            LocalFree(sid_str.cast());
            let sddl: Vec<u16> = format!("D:P(A;;GA;;;{sid})(A;;GA;;;SY)").encode_utf16().chain([0]).collect();
            let mut sd = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut()) == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(sd))
        }
    }

    fn create(&self, path: &str, first: bool) -> io::Result<NamedPipeServer> {
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0,
            bInheritHandle: 0,
        };
        // SAFETY: `sa` and the descriptor it points to outlive the call.
        unsafe {
            ServerOptions::new()
                .first_pipe_instance(first)
                .reject_remote_clients(true)
                .create_with_security_attributes_raw(path, (&mut sa as *mut SECURITY_ATTRIBUTES).cast())
        }
    }
}

impl Drop for PipeSecurity {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW, freed once.
        unsafe { windows_sys::Win32::Foundation::LocalFree(self.0) };
    }
}

/// What the control-pipe server needs, shared by its restarts.
#[derive(Clone)]
struct CtlService {
    path: Arc<str>,
    security: Arc<PipeSecurity>,
    tx: mpsc::Sender<Ctl>,
    read_limit: Duration,
    retry_cap: Duration,
    stop: watch::Receiver<bool>,
}

impl CtlService {
    /// Keep the control pipe up until `stop`: a server that dies (it shouldn't: it retries forever) is restarted, so
    /// the listener is never left without its control pipe.
    async fn supervise(self, first: NamedPipeServer) {
        let mut first = Some(first);
        let mut backoff = Backoff::new(self.retry_cap);
        loop {
            let server = match first.take() {
                Some(s) => s,
                None => create_forever(&self.path, || self.security.create(&self.path, true), self.retry_cap).await,
            };
            let mut inner = JoinSet::new();
            inner.spawn(self.clone().serve(server));
            match inner.join_next().await {
                Some(Ok(())) => return,
                Some(Err(e)) => {
                    let (wait, _) = backoff.next();
                    tracing::error!(error = %e, retry_in_ms = wait.as_millis() as u64, "listen: the control pipe server died; restarting it");
                    tokio::time::sleep(wait).await;
                }
                None => return,
            }
        }
    }

    /// Serve the control pipe until `stop`: each client sends one request line and gets one reply line.
    async fn serve(self, mut server: NamedPipeServer) {
        let mut stop = self.stop.clone();
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                // Stopping: the clients already answered (a `stop`'s "ok") get their reply written before the pipe goes.
                _ = async { stop.wait_for(|s| *s).await.is_ok() } => {
                    drop(server);
                    let _ = tokio::time::timeout(Duration::from_secs(1), async { while conns.join_next().await.is_some() {} }).await;
                    return;
                }
                r = server.connect() => {
                    let next = create_forever(&self.path, || self.security.create(&self.path, false), self.retry_cap).await;
                    let pipe = std::mem::replace(&mut server, next);
                    match r {
                        Ok(()) => {
                            let (tx, limit) = (self.tx.clone(), self.read_limit);
                            conns.spawn(async move {
                                if let Err(e) = ctl_client(pipe, tx, limit).await {
                                    tracing::debug!(error = %e, "listen: control client failed");
                                }
                            });
                        }
                        Err(e) => tracing::debug!(error = %e, "listen: control pipe accept failed; using a fresh instance"),
                    }
                }
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        }
    }
}

async fn ctl_client(pipe: NamedPipeServer, tx: mpsc::Sender<Ctl>, read_limit: Duration) -> io::Result<()> {
    let (r, mut w) = tokio::io::split(pipe);
    let mut line = String::new();
    // Bounded, so a client that never finishes its line can't hold a task (one line of at most 256 bytes).
    let read = async {
        let mut reader = BufReader::new(r.take(256));
        reader.read_line(&mut line).await
    };
    let reply = match tokio::time::timeout(read_limit, read).await {
        Ok(Ok(_)) => match CtlCommand::parse(&line) {
            Ok(cmd) => {
                let (reply, rx) = oneshot::channel();
                if tx.send(Ctl { cmd, reply }).await.is_err() {
                    "err the listener is stopping".to_string()
                } else {
                    rx.await.unwrap_or_else(|_| "err the listener is stopping".into())
                }
            }
            Err(e) => format!("err {e}"),
        },
        _ => return Ok(()),
    };
    w.write_all(format!("{reply}\n").as_bytes()).await?;
    w.flush().await
}

// ───────────────────────────── game pipes ─────────────────────────────

/// A game connection accepted on one of our pipes, not yet served.
struct Accepted {
    kind: Kind,
    path: Arc<str>,
    pipe: NamedPipeServer,
}

/// Accept on one game pipe, handing every connection to the listener, until the listener is gone. Never gives up on
/// a pipe instance that can't be created or a failing accept: both are retried with capped back-off.
async fn feed(kind: Kind, path: Arc<str>, mut server: NamedPipeServer, tx: mpsc::Sender<Accepted>, cap: Duration) {
    let mut failures = Backoff::new(cap);
    loop {
        let accepted = server.connect().await;
        if let Err(e) = &accepted {
            // A broken instance: replace it, after a pause so a persistent error can't spin.
            let (wait, log) = failures.next();
            if log {
                tracing::warn!(pipe = %path, error = %e, attempt = failures.attempt, "listen: accept failed; recreating the pipe instance");
            }
            tokio::time::sleep(wait).await;
        }
        let next = create_forever(&path, || pipes::create_instance(&path), cap).await;
        let pipe = std::mem::replace(&mut server, next);
        if accepted.is_ok() {
            failures = Backoff::new(cap);
            if tx.send(Accepted { kind, path: path.clone(), pipe }).await.is_err() {
                return;
            }
        }
    }
}

/// A pipe creation failed because the pipe exists (`first_pipe_instance`: `ERROR_ACCESS_DENIED`) or all its
/// instances are busy (`ERROR_PIPE_BUSY`): another process serves it.
fn pipes_held(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 231))
}

/// Bind the game pipes (failing if any exists: another launcher, or `run`, has them).
fn bind_game_pipes(names: &PipeNames, tx: &mpsc::Sender<Accepted>, cap: Duration) -> io::Result<JoinSet<()>> {
    let mut set = JoinSet::new();
    for (kind, path) in [
        (Kind::GameStart, &names.game_start),
        (Kind::ApiProcess, &names.api_process),
        (Kind::Ipc, &names.ipc),
        (Kind::Aux, &names.aux),
    ] {
        // On failure `set` drops, aborting (and closing) the pipes already bound.
        let server = ServerOptions::new().first_pipe_instance(true).create(path)?;
        set.spawn(feed(kind, Arc::from(path.as_str()), server, tx.clone(), cap));
    }
    Ok(set)
}

/// A stream whose first bytes were already read (to learn the product) and are replayed to the handler.
struct Prefixed<S> {
    prefix: Vec<u8>,
    pos: usize,
    inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for Prefixed<S> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pos < this.prefix.len() {
            let n = buf.remaining().min(this.prefix.len() - this.pos);
            buf.put_slice(&this.prefix[this.pos..this.pos + n]);
            this.pos += n;
            if this.pos == this.prefix.len() {
                this.prefix = Vec::new();
                this.pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Prefixed<S> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// A connection whose first request was read (or which sent none within the peek timeout); every byte read so far is
/// replayed to whoever serves it.
struct Peeked {
    kind: Kind,
    path: Arc<str>,
    stream: Prefixed<NamedPipeServer>,
    /// A whole first request arrived.
    framed: bool,
    /// The product that request names, if it names one.
    named: Option<u32>,
}

impl Peeked {
    fn session_product(&self) -> Option<u32> {
        session_product(self.kind, self.framed, self.named)
    }

    fn foreign_to(&self, product_id: u32) -> bool {
        foreign(self.kind, self.named, product_id)
    }
}

/// The product a new connection should open a session for: the one its first request named, or for a `game_start`
/// naming none Siege's (as in launcher mode). `None`: nothing we can serve.
fn session_product(kind: Kind, framed: bool, named: Option<u32>) -> Option<u32> {
    if !framed {
        return None;
    }
    named.or((kind == Kind::GameStart).then_some(SIEGE_PRODUCT_ID))
}

/// A connection that named another product than the session's (`product_id`). `uplay_aux` is exempt: a game may
/// activate a different uplay id there (the handler accepts it).
fn foreign(kind: Kind, named: Option<u32>, product_id: u32) -> bool {
    kind != Kind::Aux && named.is_some_and(|p| p != product_id)
}

/// The product a connection's first request names, if any.
fn named_product(kind: Kind, frame: &[u8]) -> Option<u32> {
    let p = match kind {
        Kind::GameStart => GameStartIn::decode(frame).ok()?.info().and_then(|i| i.product_id),
        Kind::ApiProcess => ApiProcessIn::decode(frame).ok()?.register.map(|r| r.product_id),
        Kind::Ipc => IpcReq::decode(frame).ok()?.init.map(|i| i.product_id),
        Kind::Aux => crate::uplay_aux::Req::decode(frame).ok()?.init_req.map(|i| i.uplay_id),
        Kind::Overlay | Kind::Control | Kind::Stub => None,
    };
    p.filter(|p| *p != 0)
}

/// Read one frame into `buf` (header included). `Ok(false)`: the client left first. Cancel-safe: whatever was read
/// before a cancellation stays in `buf`.
async fn read_first_frame<R: AsyncRead + Unpin>(r: &mut R, buf: &mut Vec<u8>) -> io::Result<bool> {
    let mut chunk = [0u8; 4096];
    loop {
        // The bytes the frame still needs (its header first); never more, so nothing after it is read.
        let missing = if buf.len() < 4 {
            4 - buf.len()
        } else {
            let len = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if len > crate::MAX_FRAME_LEN {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame length {len} exceeds the limit")));
            }
            (4 + len).saturating_sub(buf.len())
        };
        if missing == 0 {
            return Ok(true);
        }
        let take = missing.min(chunk.len());
        let n = r.read(&mut chunk[..take]).await?;
        if n == 0 {
            return Ok(false);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// Read `acc`'s first request (within `limit`) to learn its product. `None`: the client left, or sent something that
/// is not a frame (the connection is dropped).
async fn peek(acc: Accepted, limit: Duration) -> Option<Peeked> {
    let Accepted { kind, path, mut pipe } = acc;
    let mut buf = Vec::new();
    let framed = match tokio::time::timeout(limit, read_first_frame(&mut pipe, &mut buf)).await {
        Ok(Ok(true)) => true,
        Ok(Ok(false)) => return None,
        Ok(Err(e)) => {
            tracing::info!(pipe = %path, error = %e, "listen: unreadable first request; connection dropped");
            return None;
        }
        Err(_) => false,
    };
    let named = if framed { named_product(kind, &buf[4..]) } else { None };
    Some(Peeked { kind, path, stream: Prefixed { prefix: buf, pos: 0, inner: pipe }, framed, named })
}

// ───────────────────────────── a game session ─────────────────────────────

struct Active {
    state: Arc<AppState>,
    product_id: u32,
    /// A game has connected (a `prewarm` session is unclaimed until then: its first connection is checked against
    /// its product).
    claimed: bool,
    /// `product_id` was named by the game itself (`uplay_ipc`, `uplay_api_process` or `game_start`); only then are
    /// other products' connections dropped. A prewarm and a session `uplay_aux` opened are not: `uplay_aux`'s
    /// `InitReq` may name another uplay id than the game's, so the first of those other pipes to name a product
    /// either confirms it or replaces the session with one for that product.
    confirmed: bool,
    tasks: JoinSet<()>,
    /// Game connections, plus the `daisy-app` control pipe's accept loop (whose connections are its own).
    conns: JoinSet<()>,
    overlay: Option<(watch::Sender<bool>, JoinSet<()>)>,
    /// Resolves when the session should end.
    end: Pin<Box<dyn Future<Output = ExitReason> + Send>>,
}

impl Active {
    fn start(cfg: &ListenConfig, factory: &dyn SessionFactory, req: &SessionRequest) -> Option<Self> {
        let started = std::time::Instant::now();
        let parts = match std::panic::catch_unwind(AssertUnwindSafe(|| factory.start(req))) {
            Ok(p) => p,
            Err(_) => {
                tracing::error!(product_id = req.product_id, "listen: the game session could not be built (panic); staying dormant");
                return None;
            }
        };
        let SessionParts { state, tasks, overlay } = parts;
        let mut conns = JoinSet::new();
        // The in-game overlay pipe first, synchronously: `overlay64.dll` connects once, just before the game's
        // `InitReq` (10–25 ms after the `uplay_api_process` registration that opened this session), and never
        // retries. Session-scoped like the control pipe: closed with every connection at teardown.
        for (kind, path, what) in [
            (Kind::Overlay, &cfg.pipes.overlay, "in-game overlay pipe"),
            (Kind::Control, &cfg.pipes.control, "daisy-app control pipe"),
        ] {
            match ServerOptions::new().first_pipe_instance(true).create(path) {
                Ok(server) => {
                    let lp = pipes::accept_loop(kind, Arc::from(path.as_str()), server, state.clone(), Arc::new(pipes::create_instance));
                    conns.spawn(async move {
                        if let Err(e) = lp.await {
                            tracing::warn!(error = %e, "listen: the {what} stopped");
                        }
                    });
                }
                Err(e) => tracing::warn!(pipe = %path, error = %e, "listen: no {what} this session"),
            }
        }
        let overlay = overlay.map(|launcher| {
            let (stop, stop_rx) = watch::channel(false);
            let mut set = JoinSet::new();
            set.spawn(overlay_spawn::supervise(state.clone(), launcher, stop_rx, cfg.overlay.clone()));
            (stop, set)
        });
        let startup = if req.trigger == Trigger::Prewarm { cfg.prewarm_timeout } else { cfg.startup_timeout };
        let (st, grace, poll) = (state.clone(), cfg.grace, cfg.poll);
        let end = Box::pin(async move { lifecycle::wait_for_exit(&st, grace, startup, poll).await });
        tracing::info!(product_id = req.product_id, trigger = ?req.trigger, ms = started.elapsed().as_millis() as u64, "listen: game session started");
        let claimed = req.trigger != Trigger::Prewarm;
        Some(Self { state, product_id: req.product_id, claimed, confirmed: claimed, tasks, conns, overlay, end })
    }

    fn serve<S>(&mut self, kind: Kind, path: Arc<str>, stream: S)
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        self.conns.spawn(pipes::serve_connection(kind, path, stream, self.state.clone()));
    }

    /// Back to nothing: connections closed (daisy-app sees its pipe go and quits), the overlay given its grace, every
    /// task aborted and awaited, the state dropped.
    async fn teardown(self, overlay_grace: Duration) {
        let Self { state, product_id, mut tasks, mut conns, overlay, end, .. } = self;
        drop(end);
        state.close();
        conns.abort_all();
        while conns.join_next().await.is_some() {}
        if let Some((stop, mut set)) = overlay {
            stop.send_replace(true);
            if tokio::time::timeout(overlay_grace + Duration::from_secs(1), set.join_next()).await.is_err() {
                tracing::warn!("listen: the overlay supervisor did not finish; aborting it");
            }
            set.abort_all();
            while set.join_next().await.is_some() {}
        }
        tasks.abort_all();
        while let Some(r) = tasks.join_next().await {
            if let Err(e) = r {
                if e.is_panic() {
                    tracing::error!("listen: a session task had panicked");
                }
            }
        }
        // Tasks the session's connections started ([`AppState::spawn`]) stop at their next poll once closed.
        let weak = Arc::downgrade(&state);
        drop(state);
        for _ in 0..100 {
            if weak.strong_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let lingering = weak.strong_count();
        if lingering > 0 {
            tracing::warn!(lingering, "listen: the session state is still referenced after teardown");
        }
        tracing::info!(product_id, "listen: game session ended");
    }
}

// ───────────────────────────── pauses ─────────────────────────────

/// The processes (`run`s) the game pipes are given up for; they come back once every one has exited.
#[derive(Default)]
struct Pausers {
    waits: JoinSet<u32>,
    pids: BTreeMap<u32, AbortHandle>,
}

impl Pausers {
    fn with(pid: u32) -> io::Result<Self> {
        let mut p = Self::default();
        p.add(pid)?;
        Ok(p)
    }

    fn add(&mut self, pid: u32) -> io::Result<()> {
        if self.pids.contains_key(&pid) {
            return Ok(());
        }
        let mut watch = PidWatch::new(pid)?;
        let h = self.waits.spawn(async move {
            watch.exited().await;
            pid
        });
        self.pids.insert(pid, h);
        Ok(())
    }

    /// Stop waiting for `pid`; whether it was one.
    fn remove(&mut self, pid: u32) -> bool {
        self.pids.remove(&pid).inspect(AbortHandle::abort).is_some()
    }

    fn clear(&mut self) {
        self.pids.clear();
        self.waits.abort_all();
    }

    fn is_empty(&self) -> bool {
        self.pids.is_empty()
    }

    fn status(&self) -> String {
        let pids: Vec<String> = self.pids.keys().map(u32::to_string).collect();
        format!("paused {}", pids.join(","))
    }

    /// The next pausing process to exit (no longer counted); never while there is none.
    async fn next_exit(&mut self) -> u32 {
        loop {
            match self.waits.join_next_with_id().await {
                Some(Ok((id, pid))) if self.pids.get(&pid).map(AbortHandle::id) == Some(id) => {
                    self.pids.remove(&pid);
                    return pid;
                }
                // Aborted by `remove` or `clear`, or superseded.
                Some(_) => {}
                None => std::future::pending::<()>().await,
            }
        }
    }
}

// ───────────────────────────── the listener ─────────────────────────────

struct Listener {
    cfg: ListenConfig,
    factory: Arc<dyn SessionFactory>,
    ctl_rx: mpsc::Receiver<Ctl>,
    acc_tx: mpsc::Sender<Accepted>,
    acc_rx: mpsc::Receiver<Accepted>,
    feeds: JoinSet<()>,
    peeks: JoinSet<Option<Peeked>>,
    watched: Option<PidWatch>,
    /// End once the running game session is over (a `stop`, or the watched process exited during it).
    exit_after_session: Option<ListenExit>,
}

/// What comes after a mode.
enum Next {
    Dormant,
    Active(Box<Active>),
    Paused(Pausers),
    /// Take the game pipes back (after a pause, or a game pipe that stopped).
    Rebind,
    Exit(ListenExit),
}

/// Resolves when the watched process exits; never without one.
async fn watched_exit(w: &mut Option<PidWatch>) {
    match w {
        Some(w) => w.exited().await,
        None => std::future::pending().await,
    }
}

const BUSY_SESSION: &str = "busy a game session is active";

/// Serve the game pipes dormant until a game connects; see the module docs. Returns on `stop` or when the
/// `watch_pid` process has exited. Game pipes another process holds at startup are waited for (status `paused`),
/// as after a pause. An `Err` means it could not start: the control pipe is taken (another listener), a game pipe
/// could not be created for another reason, or `watch_pid` can't be watched.
pub async fn listen(cfg: ListenConfig, factory: Arc<dyn SessionFactory>, watch_pid: Option<u32>) -> io::Result<ListenExit> {
    let watched = watch_pid.map(PidWatch::new).transpose()?;
    let security = Arc::new(PipeSecurity::current_user()?);
    let ctl_first = security.create(&cfg.ctl_pipe, true)?;
    let (ctl_tx, ctl_rx) = mpsc::channel(8);
    let (acc_tx, acc_rx) = mpsc::channel(16);
    // Another process (a launcher, a `run`, a game's own stub) holding the game pipes: wait for them like after a
    // pause instead of failing, so the listener is up (and answers `stop`/`status`) once they are free.
    let (feeds, mut next) = match bind_game_pipes(&cfg.pipes, &acc_tx, cfg.retry_cap) {
        Ok(feeds) => {
            tracing::info!(ctl = %cfg.ctl_pipe, ?watch_pid, "listen: dormant; the game pipes are up");
            (feeds, Next::Dormant)
        }
        Err(e) if pipes_held(&e) => {
            tracing::warn!(ctl = %cfg.ctl_pipe, ?watch_pid, error = %e, "listen: the game pipes are taken by another process; waiting for them");
            (JoinSet::new(), Next::Rebind)
        }
        Err(e) => return Err(e),
    };
    let (ctl_stop, stop) = watch::channel(false);
    let ctl = CtlService { path: Arc::from(cfg.ctl_pipe.as_str()), security, tx: ctl_tx, read_limit: cfg.ctl_read_timeout, retry_cap: cfg.retry_cap, stop };
    let mut background = JoinSet::new();
    background.spawn(ctl.supervise(ctl_first));
    let mut l = Listener { cfg, factory, ctl_rx, acc_tx, acc_rx, feeds, peeks: JoinSet::new(), watched, exit_after_session: None };
    let exit = loop {
        next = match next {
            Next::Dormant => l.dormant().await,
            Next::Active(a) => l.active(*a).await,
            Next::Paused(p) => l.paused(p).await,
            Next::Rebind => l.rebind().await,
            Next::Exit(e) => break e,
        };
    };
    // The game pipes close first (nothing more is served), then the control pipe once its replies are out.
    l.release_game_pipes().await;
    drop(l);
    ctl_stop.send_replace(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), background.join_next()).await;
    background.abort_all();
    while background.join_next().await.is_some() {}
    tracing::info!(?exit, "listen: stopped");
    Ok(exit)
}

impl Listener {
    /// Nothing but blocking waits: a game connection, a control request, the watched process.
    async fn dormant(&mut self) -> Next {
        loop {
            tokio::select! {
                Some(Ctl { cmd, reply }) = self.ctl_rx.recv() => match cmd {
                    CtlCommand::Stop | CtlCommand::StopNow => {
                        let _ = reply.send("ok".into());
                        return Next::Exit(ListenExit::Stopped);
                    }
                    CtlCommand::Status => drop(reply.send("dormant".into())),
                    CtlCommand::Resume { .. } => drop(reply.send("ok".into())),
                    CtlCommand::Pause { pid } => match Pausers::with(pid) {
                        Ok(p) => {
                            self.release_game_pipes().await;
                            tracing::info!(pid, "listen: paused; the game pipes are closed until that process exits");
                            let _ = reply.send("ok paused".into());
                            return Next::Paused(p);
                        }
                        Err(e) => drop(reply.send(format!("err cannot watch process {pid}: {e}"))),
                    },
                    CtlCommand::Prewarm { product_id, account } => {
                        let req = SessionRequest { product_id, account, trigger: Trigger::Prewarm };
                        match Active::start(&self.cfg, self.factory.as_ref(), &req) {
                            Some(a) => {
                                let _ = reply.send("ok".into());
                                return Next::Active(Box::new(a));
                            }
                            None => drop(reply.send("err the session could not be started".into())),
                        }
                    }
                },
                () = watched_exit(&mut self.watched) => {
                    tracing::info!("listen: the watched process exited");
                    return Next::Exit(ListenExit::WatchedProcessExited);
                }
                Some(acc) = self.acc_rx.recv() => {
                    let limit = self.cfg.peek_timeout;
                    self.peeks.spawn(peek(acc, limit));
                }
                Some(r) = self.peeks.join_next(), if !self.peeks.is_empty() => {
                    let Ok(Some(p)) = r else { continue };
                    let Some(product_id) = p.session_product() else {
                        tracing::info!(pipe = %p.path, framed = p.framed, "listen: a new connection named no product; dropped");
                        continue;
                    };
                    let trigger = if p.kind == Kind::GameStart { Trigger::GameStart } else { Trigger::Game };
                    let req = SessionRequest { product_id, account: None, trigger };
                    tracing::info!(product_id, pipe = %p.path, "listen: a game connected");
                    // On failure the connection drops; the game carries on as it would without a launcher.
                    if let Some(mut a) = Active::start(&self.cfg, self.factory.as_ref(), &req) {
                        // uplay_aux's uplay id may not be the game's: provisional until the game names its own.
                        a.confirmed = p.kind != Kind::Aux;
                        a.serve(p.kind, p.path, p.stream);
                        return Next::Active(Box::new(a));
                    }
                }
                Some(r) = self.feeds.join_next(), if !self.feeds.is_empty() => {
                    tracing::error!(error = ?r.err(), "listen: a game pipe stopped; binding them all again");
                    self.release_game_pipes().await;
                    return Next::Rebind;
                }
            }
        }
    }

    async fn active(&mut self, mut a: Active) -> Next {
        let mut feeds_broken = false;
        loop {
            tokio::select! {
                Some(Ctl { cmd, reply }) = self.ctl_rx.recv() => match cmd {
                    // `stop now`, or no game in the session yet (an unclaimed prewarm): nothing to wait for.
                    CtlCommand::StopNow | CtlCommand::Stop if cmd == CtlCommand::StopNow || !a.claimed => {
                        tracing::info!(?cmd, product_id = a.product_id, "listen: stopping now; tearing down the game session");
                        a.teardown(self.cfg.overlay.grace).await;
                        let _ = reply.send("ok".into());
                        return Next::Exit(ListenExit::Stopped);
                    }
                    // A game is running: never pull its pipes (a plugin reload, an update); end once it is gone.
                    CtlCommand::Stop | CtlCommand::StopNow => {
                        tracing::info!(product_id = a.product_id, "listen: stop requested; stopping once the game is gone");
                        self.exit_after_session.get_or_insert(ListenExit::Stopped);
                        let _ = reply.send("ok stopping after session".into());
                    }
                    CtlCommand::Status => drop(reply.send(format!("active {}", a.product_id))),
                    CtlCommand::Resume { .. } => drop(reply.send("ok".into())),
                    // An unclaimed prewarm gives way to `run`.
                    CtlCommand::Pause { pid } if !a.claimed => match Pausers::with(pid) {
                        Ok(p) => {
                            tracing::info!(pid, prewarmed = a.product_id, "listen: pause pre-empts the prewarmed session");
                            a.teardown(self.cfg.overlay.grace).await;
                            self.release_game_pipes().await;
                            let _ = reply.send("ok paused".into());
                            return Next::Paused(p);
                        }
                        Err(e) => drop(reply.send(format!("err cannot watch process {pid}: {e}"))),
                    },
                    CtlCommand::Pause { .. } | CtlCommand::Prewarm { .. } => {
                        drop(reply.send(format!("{BUSY_SESSION} (product {})", a.product_id)))
                    }
                },
                () = watched_exit(&mut self.watched) => {
                    tracing::info!("listen: the watched process exited; stopping once this game session ends");
                    self.watched = None;
                    self.exit_after_session.get_or_insert(ListenExit::WatchedProcessExited);
                }
                Some(acc) = self.acc_rx.recv() => {
                    let limit = self.cfg.peek_timeout;
                    self.peeks.spawn(peek(acc, limit));
                }
                Some(r) = self.peeks.join_next(), if !self.peeks.is_empty() => {
                    let Ok(Some(p)) = r else { continue };
                    if a.confirmed {
                        if p.foreign_to(a.product_id) {
                            tracing::warn!(pipe = %p.path, product_id = ?p.named, serving = a.product_id, "listen: a connection for another game during a session; dropped");
                        } else {
                            a.serve(p.kind, p.path, p.stream);
                        }
                        continue;
                    }
                    // The product isn't the game's own word yet (a prewarm, or a session uplay_aux opened).
                    let Some(product_id) = p.session_product() else {
                        if a.claimed {
                            // A game is running: requests naming no product are its own, as in any session.
                            a.serve(p.kind, p.path, p.stream);
                        } else {
                            tracing::info!(pipe = %p.path, "listen: a new connection named no product; dropped");
                        }
                        continue;
                    };
                    if p.kind == Kind::Aux {
                        // uplay_aux's uplay id may not be the game's: it neither confirms nor changes the product.
                        a.claimed = true;
                        a.serve(p.kind, p.path, p.stream);
                        continue;
                    }
                    if product_id == a.product_id {
                        a.claimed = true;
                        a.confirmed = true;
                        a.serve(p.kind, p.path, p.stream);
                        continue;
                    }
                    // Opened for another product (a prewarm, or uplay_aux's uplay id): start over for this one.
                    if a.claimed {
                        tracing::info!(provisional = a.product_id, product_id, pipe = %p.path, "listen: the game named another product than uplay_aux did; replacing the session");
                    } else {
                        tracing::info!(prewarmed = a.product_id, product_id, "listen: a different game connected; replacing the prewarmed session");
                    }
                    a.teardown(self.cfg.overlay.grace).await;
                    let trigger = if p.kind == Kind::GameStart { Trigger::GameStart } else { Trigger::Game };
                    let req = SessionRequest { product_id, account: None, trigger };
                    match Active::start(&self.cfg, self.factory.as_ref(), &req) {
                        Some(n) => {
                            a = n;
                            a.serve(p.kind, p.path, p.stream);
                        }
                        None => return self.after_session(feeds_broken),
                    }
                }
                reason = &mut a.end => {
                    tracing::info!(?reason, product_id = a.product_id, "listen: the game is gone; ending its session");
                    return match self.end_session(a).await {
                        Some(_) if self.exit_after_session.is_some() => self.after_session(feeds_broken),
                        // Paused and resumed again while the session wound down: the pipes were released.
                        Some(p) if p.is_empty() => Next::Rebind,
                        Some(p) => Next::Paused(p),
                        None => self.after_session(feeds_broken),
                    };
                }
                Some(_) = a.conns.join_next(), if !a.conns.is_empty() => {}
                Some(r) = a.tasks.join_next(), if !a.tasks.is_empty() => {
                    if let Err(e) = r {
                        if e.is_panic() {
                            tracing::error!("listen: a session task panicked; the session carries on without it");
                        }
                    }
                }
                // The game keeps the connections it has; the pipes are bound again after the session.
                Some(r) = self.feeds.join_next(), if !self.feeds.is_empty() => {
                    tracing::error!(error = ?r.err(), "listen: a game pipe stopped during a session");
                    feeds_broken = true;
                }
            }
        }
    }

    /// Tear down a finished session while still answering control requests, so a `run` asking to pause right after
    /// a game exits isn't kept waiting for the overlay and the session's tasks to wind down. A `pause` closes the game
    /// pipes at once (they are the listener's, not the session's) and is answered then; the pausers it collected are
    /// returned (the pipes are closed whenever they are `Some`).
    async fn end_session(&mut self, a: Active) -> Option<Pausers> {
        let product_id = a.product_id;
        let teardown = a.teardown(self.cfg.overlay.grace);
        tokio::pin!(teardown);
        let mut pausers: Option<Pausers> = None;
        loop {
            tokio::select! {
                () = &mut teardown => return pausers,
                Some(Ctl { cmd, reply }) = self.ctl_rx.recv() => match cmd {
                    CtlCommand::Stop | CtlCommand::StopNow => {
                        self.exit_after_session.get_or_insert(ListenExit::Stopped);
                        let _ = reply.send("ok".into());
                    }
                    CtlCommand::Status => drop(reply.send(match &pausers {
                        Some(p) => p.status(),
                        None => format!("active {product_id}"),
                    })),
                    CtlCommand::Resume { pid } => {
                        if let Some(p) = pausers.as_mut() {
                            match pid {
                                Some(pid) => drop(p.remove(pid)),
                                None => p.clear(),
                            }
                        }
                        let _ = reply.send("ok".into());
                    }
                    CtlCommand::Pause { pid } => {
                        let added = match pausers.as_mut() {
                            Some(p) => p.add(pid),
                            None => Pausers::with(pid).map(|p| {
                                pausers = Some(p);
                            }),
                        };
                        match added {
                            Ok(()) => {
                                // A no-op after an earlier pause released them.
                                self.release_game_pipes().await;
                                tracing::info!(pid, "listen: paused while the last session winds down; the game pipes are closed");
                                let _ = reply.send("ok paused".into());
                            }
                            Err(e) => drop(reply.send(format!("err cannot watch process {pid}: {e}"))),
                        }
                    }
                    CtlCommand::Prewarm { .. } => drop(reply.send(format!("{BUSY_SESSION} (product {product_id})"))),
                },
            }
        }
    }

    fn after_session(&mut self, feeds_broken: bool) -> Next {
        if let Some(exit) = self.exit_after_session.take() {
            return Next::Exit(exit);
        }
        if feeds_broken {
            self.feeds.abort_all();
            return Next::Rebind;
        }
        tracing::info!("listen: dormant");
        Next::Dormant
    }

    /// The game pipes are closed (for `run`) until every pausing process has exited or `resume` comes.
    async fn paused(&mut self, mut p: Pausers) -> Next {
        loop {
            tokio::select! {
                pid = p.next_exit() => {
                    tracing::info!(pid, waiting_for = p.pids.len(), "listen: a pausing process exited");
                    if p.is_empty() {
                        break;
                    }
                }
                Some(Ctl { cmd, reply }) = self.ctl_rx.recv() => match cmd {
                    CtlCommand::Stop | CtlCommand::StopNow => {
                        let _ = reply.send("ok".into());
                        return Next::Exit(ListenExit::Stopped);
                    }
                    CtlCommand::Resume { pid: None } => {
                        p.clear();
                        let _ = reply.send("ok".into());
                        tracing::info!("listen: resumed");
                        break;
                    }
                    CtlCommand::Resume { pid: Some(pid) } => {
                        let known = p.remove(pid);
                        let _ = reply.send(if known { "ok".into() } else { format!("err not paused by {pid}") });
                        if p.is_empty() {
                            tracing::info!("listen: resumed");
                            break;
                        }
                    }
                    CtlCommand::Status => drop(reply.send(p.status())),
                    CtlCommand::Pause { pid } => match p.add(pid) {
                        Ok(()) => drop(reply.send("ok paused".into())),
                        Err(e) => drop(reply.send(format!("err cannot watch process {pid}: {e}"))),
                    },
                    CtlCommand::Prewarm { .. } => drop(reply.send("busy paused".into())),
                },
                () = watched_exit(&mut self.watched) => return Next::Exit(ListenExit::WatchedProcessExited),
            }
        }
        Next::Rebind
    }

    /// Close the game pipes and drop anything accepted but not yet served.
    async fn release_game_pipes(&mut self) {
        self.feeds.abort_all();
        while self.feeds.join_next().await.is_some() {}
        self.peeks.abort_all();
        while self.peeks.join_next().await.is_some() {}
        while self.acc_rx.try_recv().is_ok() {}
    }

    /// Take the game pipes back, retrying forever (capped back-off) while another process still holds them, and
    /// answering control requests meanwhile: it counts as paused until then.
    async fn rebind(&mut self) -> Next {
        let mut backoff = Backoff::new(self.cfg.retry_cap);
        loop {
            let e = match bind_game_pipes(&self.cfg.pipes, &self.acc_tx, self.cfg.retry_cap) {
                Ok(f) => {
                    self.feeds = f;
                    tracing::info!("listen: dormant; the game pipes are up again");
                    return Next::Dormant;
                }
                Err(e) => e,
            };
            let (wait, log) = backoff.next();
            if log {
                tracing::info!(error = %e, attempt = backoff.attempt, retry_in_ms = wait.as_millis() as u64, "listen: the game pipes are still taken; retrying");
            }
            let retry = tokio::time::sleep(wait);
            tokio::pin!(retry);
            loop {
                tokio::select! {
                    () = &mut retry => break,
                    Some(Ctl { cmd, reply }) = self.ctl_rx.recv() => match cmd {
                        CtlCommand::Stop | CtlCommand::StopNow => {
                            let _ = reply.send("ok".into());
                            return Next::Exit(ListenExit::Stopped);
                        }
                        CtlCommand::Status => drop(reply.send("paused".into())),
                        CtlCommand::Resume { .. } => drop(reply.send("ok".into())),
                        CtlCommand::Pause { pid } => match Pausers::with(pid) {
                            Ok(p) => {
                                let _ = reply.send("ok paused".into());
                                return Next::Paused(p);
                            }
                            Err(e) => drop(reply.send(format!("err cannot watch process {pid}: {e}"))),
                        },
                        CtlCommand::Prewarm { .. } => drop(reply.send("busy taking the game pipes back".into())),
                    },
                    () = watched_exit(&mut self.watched) => return Next::Exit(ListenExit::WatchedProcessExited),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ctl_commands_round_trip() {
        for cmd in [
            CtlCommand::Stop,
            CtlCommand::StopNow,
            CtlCommand::Resume { pid: None },
            CtlCommand::Resume { pid: Some(77) },
            CtlCommand::Status,
            CtlCommand::Pause { pid: 4242 },
            CtlCommand::Prewarm { product_id: 1843, account: None },
            CtlCommand::Prewarm { product_id: 3352, account: Some("Some Name".into()) },
        ] {
            assert_eq!(CtlCommand::parse(&cmd.to_line()), Ok(cmd.clone()), "{cmd:?}");
        }
        for bad in ["", "stop later", "pause", "pause x", "resume x", "prewarm", "prewarm abc", "reboot"] {
            assert!(CtlCommand::parse(bad).is_err(), "{bad:?}");
        }
        assert_eq!(CtlCommand::parse("  prewarm 1843   Bob \r\n"), Ok(CtlCommand::Prewarm { product_id: 1843, account: Some("Bob".into()) }));
        assert_eq!(CtlCommand::parse("stop   now\n"), Ok(CtlCommand::StopNow));
    }

    #[test]
    fn a_listener_serves_its_own_product_only() {
        assert!(serves_product("dormant", 1843));
        assert!(serves_product("active 1843", 1843));
        assert!(!serves_product("active 3352", 1843), "busy with another game");
        assert!(!serves_product("paused 77", 1843));
        assert!(!serves_product("paused", 1843));
        assert!(!serves_product("err x", 1843));
    }

    #[test]
    fn the_first_request_names_the_product() {
        use crate::proto::{GameStartInfo, GameStartRequest, InitReq, ProcessRegIn};
        let ipc = IpcReq { init: Some(InitReq { product_id: 1843, pid: 1, api_version: 1, ..Default::default() }), ..Default::default() };
        assert_eq!(named_product(Kind::Ipc, &ipc.encode_to_vec()), Some(1843));
        let reg = ApiProcessIn { register: Some(ProcessRegIn { product_id: 3352, pid: 1, api_version: 1, unknown5: 1 }) };
        assert_eq!(named_product(Kind::ApiProcess, &reg.encode_to_vec()), Some(3352));
        let aux = crate::uplay_aux::Req {
            request_id: Some(1),
            init_req: Some(crate::uplay_aux::InitReq { uplay_id: 3352, dev_args: None }),
            activate_req: None,
        };
        assert_eq!(named_product(Kind::Aux, &aux.encode_to_vec()), Some(3352));
        let gs = |p| GameStartIn { request: Some(GameStartRequest { info: Some(GameStartInfo { product_id: p, ..Default::default() }) }) };
        assert_eq!(named_product(Kind::GameStart, &gs(Some(635)).encode_to_vec()), Some(635));
        assert_eq!(named_product(Kind::GameStart, &gs(None).encode_to_vec()), None);
        assert_eq!(named_product(Kind::Ipc, &IpcReq::default().encode_to_vec()), None);
        assert_eq!(named_product(Kind::Ipc, &[0xff, 0xff, 0xff]), None);
    }

    #[test]
    fn a_peeked_connection_is_judged_by_its_kind() {
        assert_eq!(session_product(Kind::GameStart, true, None), Some(SIEGE_PRODUCT_ID), "launcher mode's default");
        assert_eq!(session_product(Kind::Ipc, true, None), None);
        assert_eq!(session_product(Kind::GameStart, false, None), None, "silent: not a session");
        assert_eq!(session_product(Kind::Ipc, true, Some(3352)), Some(3352));
        assert!(foreign(Kind::Ipc, Some(1843), 3352));
        assert!(foreign(Kind::ApiProcess, Some(1843), 3352));
        assert!(foreign(Kind::GameStart, Some(1843), 3352));
        assert!(!foreign(Kind::Ipc, Some(3352), 3352));
        assert!(!foreign(Kind::Ipc, None, 3352), "names nothing: served");
        assert!(!foreign(Kind::GameStart, None, 3352), "game_start naming nothing: served");
        assert!(!foreign(Kind::Aux, Some(1843), 3352), "uplay_aux may name another uplay id");
    }

    #[tokio::test]
    async fn the_first_frame_is_read_whole_and_kept_on_a_timeout() {
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[0, 0, 0, 3, 1, 2, 3, 9, 9]).await.unwrap();
        let mut buf = Vec::new();
        assert!(read_first_frame(&mut b, &mut buf).await.unwrap());
        assert_eq!(buf, [0, 0, 0, 3, 1, 2, 3], "exactly one frame; the rest stays unread");

        // A partial frame, then silence: what was read is kept for the handler.
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[0, 0, 0, 5, 1]).await.unwrap();
        let mut buf = Vec::new();
        assert!(tokio::time::timeout(Duration::from_millis(100), read_first_frame(&mut b, &mut buf)).await.is_err());
        assert_eq!(buf, [0, 0, 0, 5, 1]);

        // An empty frame, an oversized length, and a client that leaves.
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&[0, 0, 0, 0]).await.unwrap();
        assert!(read_first_frame(&mut b, &mut Vec::new()).await.unwrap());
        let (mut a, mut b) = tokio::io::duplex(64);
        a.write_all(&u32::MAX.to_be_bytes()).await.unwrap();
        assert!(read_first_frame(&mut b, &mut Vec::new()).await.is_err());
        let (a, mut b) = tokio::io::duplex(64);
        drop(a);
        assert!(!read_first_frame(&mut b, &mut Vec::new()).await.unwrap());
    }

    #[test]
    fn backoff_is_capped_and_its_logs_thin_out() {
        let mut b = Backoff::new(Duration::from_millis(400));
        let waits: Vec<u64> = (0..6).map(|_| b.next().0.as_millis() as u64).collect();
        assert_eq!(waits, [50, 100, 200, 400, 400, 400]);
        let mut b = Backoff::new(Duration::from_secs(5));
        let logged: Vec<u32> = (1..=130).filter(|_| b.next().1).collect();
        assert_eq!(logged, [1, 2, 4, 8, 16, 32, 60, 64, 120, 128]);
    }

    #[tokio::test]
    async fn prefixed_replays_the_peeked_bytes_first() {
        let (mut a, b) = tokio::io::duplex(64);
        a.write_all(b"world").await.unwrap();
        drop(a);
        let mut p = Prefixed { prefix: b"hello ".to_vec(), pos: 0, inner: b };
        let mut out = String::new();
        p.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "hello world");
    }
}
