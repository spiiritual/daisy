//! Named-pipe server for the launcher's pipes, named per Windows session like the real launcher's.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::watch;
use tokio::task::JoinSet;

use crate::handler::{self, AppState};

/// The current process's Windows session id (the `<sid>` in `terminal_<sid>_…`).
pub fn current_session_id() -> io::Result<u32> {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    let mut sid = 0u32;
    // SAFETY: plain out-parameter call on our own process id; no handles are opened.
    let ok = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut sid) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(sid)
}

/// Full `\\.\pipe\…` paths for every pipe daisy-daemon may serve.
#[derive(Clone, Debug)]
pub struct PipeNames {
    pub game_start: String,
    pub api_process: String,
    pub ipc: String,
    /// `uplay_aux_ipc_pipe_`: Denuvo activation (`crate::uplay_aux`).
    pub aux: String,
    /// `uplay_overlay_ipc_pipe_`: Ubisoft's in-game `overlay64.dll` (`crate::overlay`). Only bound for a game
    /// session, never by the dormant listener.
    pub overlay: String,
    /// The Daisy control pipe (`daisy-app` ↔ daemon, newline-delimited JSON; see `daisy_ipc`).
    pub control: String,
    /// Pipes the real launcher creates that we only accept-and-log on (`--bind-stub-pipes`).
    pub stubs: Vec<String>,
}

const STUB_PIPES: &[&str] = &[
    "uplay_service_ipc_pipe_",
    "upc_api_process_ipc_pipe_standard",
    "orbit_ipc_pipe_",
    "uplay_protocol_ipc_pipe_",
    "uplay_crash_reporter_ipc_pipe_",
];

impl PipeNames {
    pub fn for_session(sid: u32) -> Self {
        Self { control: daisy_ipc::control_pipe_name(sid), ..Self::with_prefix(&format!("terminal_{sid}_")) }
    }

    /// Pipes named `<prefix><name>`; tests use a unique prefix so they never touch the real names.
    pub fn with_prefix(prefix: &str) -> Self {
        let p = |name: &str| format!(r"\\.\pipe\{prefix}{name}");
        Self {
            game_start: p("game_start_ipc_pipe_"),
            api_process: p("uplay_api_process_ipc_pipe_"),
            ipc: p("uplay_ipc_pipe_"),
            aux: p("uplay_aux_ipc_pipe_"),
            overlay: p("uplay_overlay_ipc_pipe_"),
            control: p("daisy_control"),
            stubs: STUB_PIPES.iter().map(|n| p(n)).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    GameStart,
    ApiProcess,
    Ipc,
    Aux,
    Overlay,
    Control,
    Stub,
}

pub(crate) async fn serve_connection<S>(kind: Kind, path: Arc<str>, pipe: S, state: Arc<AppState>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
{
    tracing::debug!(pipe = %path, "client connected");
    let r = match kind {
        Kind::GameStart => handler::handle_game_start(pipe, state).await,
        Kind::ApiProcess => handler::handle_api_process(pipe, state).await,
        Kind::Ipc => handler::handle_ipc(pipe, state).await,
        Kind::Aux => crate::uplay_aux::handle_uplay_aux(pipe, state).await,
        Kind::Overlay => crate::overlay::handle_overlay(pipe, state).await,
        Kind::Control => handler::handle_control(pipe, state).await,
        Kind::Stub => handler::handle_stub(path.to_string(), pipe).await,
    };
    match r {
        Ok(()) => tracing::debug!(pipe = %path, "client disconnected"),
        Err(e) => tracing::info!(pipe = %path, error = %e, "connection ended with error"),
    }
}

pub(crate) type CreatePipe = Arc<dyn Fn(&str) -> io::Result<NamedPipeServer> + Send + Sync>;

pub(crate) fn create_instance(path: &str) -> io::Result<NamedPipeServer> {
    ServerOptions::new().create(path)
}

/// Accept clients until dropped. A fresh instance is created the moment one is taken, so a client arriving during a
/// stage handoff never sees `ERROR_PIPE_BUSY`. The connections it serves are its own tasks: they end with the loop
/// (aborted with it), so stopping the pipes also closes every open connection (daisy-app then quits on its own).
pub(crate) async fn accept_loop(
    kind: Kind,
    path: Arc<str>,
    mut server: NamedPipeServer,
    state: Arc<AppState>,
    create: CreatePipe,
) -> io::Result<()> {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            r = server.connect() => {
                match r {
                    // Serve the accepted client before anything else can fail.
                    Ok(()) => drop(conns.spawn(serve_connection(kind, path.clone(), server, state.clone()))),
                    Err(e) => tracing::warn!(pipe = %path, error = %e, "accept failed; recreating pipe instance"),
                }
                server = create_with_retry(&create, &path).await?;
            }
            // Reap finished connections so a long session doesn't accumulate them.
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

/// A transient `CreateNamedPipe` failure must not take the pipes down mid-game: retry with back-off for ~30 s.
pub(crate) async fn create_with_retry(create: &CreatePipe, path: &str) -> io::Result<NamedPipeServer> {
    let mut delay = Duration::from_millis(50);
    let mut waited = Duration::ZERO;
    loop {
        match create(path) {
            Ok(s) => return Ok(s),
            Err(e) if waited < CREATE_RETRY_BUDGET => {
                tracing::warn!(pipe = %path, error = %e, retry_in_ms = delay.as_millis() as u64, "cannot create pipe instance; retrying");
                tokio::time::sleep(delay).await;
                waited += delay;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
            Err(e) => return Err(e),
        }
    }
}

const CREATE_RETRY_BUDGET: Duration = Duration::from_secs(30);

/// Bind an optional pipe (the overlay or control pipe) into `set`; a failure is logged with `without` and the game
/// pipes carry on.
pub(crate) fn bind_optional(
    set: &mut JoinSet<(Arc<str>, io::Result<()>)>,
    kind: Kind,
    path: &str,
    state: &Arc<AppState>,
    without: &str,
) {
    match ServerOptions::new().first_pipe_instance(true).create(path) {
        Ok(server) => {
            tracing::info!(pipe = %path, "listening");
            let path: Arc<str> = Arc::from(path);
            let lp = accept_loop(kind, path.clone(), server, state.clone(), Arc::new(create_instance));
            set.spawn(async move { (path, lp.await) });
        }
        Err(e) => tracing::warn!(pipe = %path, error = %e, "cannot create the pipe; {without}"),
    }
}

/// Serve the game pipes (plus stubs if asked), the in-game overlay pipe and the Daisy control pipe until `shutdown`
/// becomes `true`. Fails at once if a game pipe already exists (e.g. the real launcher is running); the overlay and
/// control pipes are best effort. The overlay pipe goes up first: `overlay64.dll` connects once, just before the
/// game's `InitReq`, and never retries.
pub async fn serve_all(
    names: PipeNames,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
    bind_stub_pipes: bool,
) -> io::Result<()> {
    let mut optional = JoinSet::new();
    bind_optional(&mut optional, Kind::Overlay, &names.overlay, &state, "running without the in-game overlay");
    bind_optional(&mut optional, Kind::Control, &names.control, &state, "running without daisy-app");

    let mut pipes = vec![
        (Kind::GameStart, names.game_start),
        (Kind::ApiProcess, names.api_process),
        (Kind::Ipc, names.ipc),
        (Kind::Aux, names.aux),
    ];
    if bind_stub_pipes {
        pipes.extend(names.stubs.into_iter().map(|p| (Kind::Stub, p)));
    }

    let mut loops = JoinSet::new();
    for (kind, path) in pipes {
        // On failure the JoinSets are dropped, which aborts every loop already started.
        let server = ServerOptions::new().first_pipe_instance(true).create(&path).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot create {path}: {e} (is another launcher running?)"))
        })?;
        tracing::info!(pipe = %path, "listening");
        loops.spawn(accept_loop(kind, Arc::from(path), server, state.clone(), Arc::new(create_instance)));
    }

    loop {
        if *shutdown.borrow_and_update() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => if changed.is_err() { break },
            Some(done) = loops.join_next() => {
                loops.abort_all();
                optional.abort_all();
                return match done {
                    Ok(Err(e)) => Err(e),
                    Ok(Ok(())) => Ok(()),
                    Err(e) => Err(io::Error::other(e)),
                };
            }
            Some(done) = optional.join_next() => {
                let (pipe, error): (Option<Arc<str>>, String) = match done {
                    Ok((pipe, Err(e))) => (Some(pipe), e.to_string()),
                    Ok((pipe, Ok(()))) => (Some(pipe), "stopped".into()),
                    Err(e) => (None, e.to_string()),
                };
                tracing::warn!(?pipe, %error, "optional pipe stopped; the game pipes carry on without it");
            }
        }
    }
    loops.abort_all();
    optional.abort_all();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing::{read_frame, write_frame};
    use crate::handler::StubAvatarProvider;
    use crate::proto::{ApiProcessIn, ApiProcessOut, ProcessRegIn};
    use prost::Message;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::net::windows::named_pipe::ClientOptions;

    struct NoAuth;
    #[async_trait::async_trait]
    impl crate::auth::AuthProvider for NoAuth {
        async fn login_steam(
            &self,
            _: &crate::auth::SteamTickets,
        ) -> Result<crate::auth::AccountSession, crate::auth::AuthError> {
            Err(crate::auth::AuthError::MissingTicket)
        }
    }

    async fn register(path: &str) {
        let mut c = loop {
            match ClientOptions::new().open(path) {
                Ok(c) => break c,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        let reg = ApiProcessIn { register: Some(ProcessRegIn { product_id: 1843, pid: 1, api_version: 1, unknown5: 1 }) };
        write_frame(&mut c, &reg.encode_to_vec()).await.unwrap();
        let f = tokio::time::timeout(Duration::from_secs(5), read_frame(&mut c)).await.expect("served").unwrap().unwrap();
        assert_eq!(ApiProcessOut::decode(f.as_slice()).unwrap(), ApiProcessOut::registered(crate::proto::OverlayInjectionMethod::Sdk));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn transient_create_failure_does_not_stop_the_pipe() {
        let path: Arc<str> = Arc::from(format!(r"\\.\pipe\daisy_unit_{}_api", std::process::id()).as_str());
        let first = ServerOptions::new().first_pipe_instance(true).create(&*path).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        // The first replacement instance fails once (e.g. a transient resource error), then works.
        let create: CreatePipe = Arc::new(move |p: &str| {
            if c2.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(io::Error::other("transient"))
            } else {
                create_instance(p)
            }
        });
        let state = Arc::new(AppState::new(Arc::new(NoAuth), Arc::new(StubAvatarProvider), 1843));
        let lp = tokio::spawn(accept_loop(Kind::ApiProcess, path.clone(), first, state, create));

        register(&path).await; // the client accepted just before the failure is still served
        register(&path).await; // and the pipe keeps accepting afterwards
        assert!(!lp.is_finished(), "accept loop survived the transient failure");
        assert!(calls.load(Ordering::SeqCst) >= 2);
        lp.abort();
    }
}
