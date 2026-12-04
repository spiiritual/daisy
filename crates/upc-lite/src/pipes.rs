//! Named-pipe server for the launcher's pipes, named per Windows session like the real launcher's.

use std::io;
use std::sync::Arc;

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

/// Full `\\.\pipe\…` paths for every pipe upc-lite may serve.
#[derive(Clone, Debug)]
pub struct PipeNames {
    pub game_start: String,
    pub api_process: String,
    pub ipc: String,
    /// Pipes the real launcher creates that we only accept-and-log on (`--bind-stub-pipes`).
    pub stubs: Vec<String>,
}

const STUB_PIPES: &[&str] = &[
    "uplay_overlay_ipc_pipe_",
    "uplay_service_ipc_pipe_",
    "upc_api_process_ipc_pipe_standard",
    "uplay_aux_ipc_pipe_",
    "orbit_ipc_pipe_",
    "uplay_protocol_ipc_pipe_",
    "uplay_crash_reporter_ipc_pipe_",
];

impl PipeNames {
    pub fn for_session(sid: u32) -> Self {
        Self::with_prefix(&format!("terminal_{sid}_"))
    }

    /// Pipes named `<prefix><name>`; tests use a unique prefix so they never touch the real names.
    pub fn with_prefix(prefix: &str) -> Self {
        let p = |name: &str| format!(r"\\.\pipe\{prefix}{name}");
        Self {
            game_start: p("game_start_ipc_pipe_"),
            api_process: p("uplay_api_process_ipc_pipe_"),
            ipc: p("uplay_ipc_pipe_"),
            stubs: STUB_PIPES.iter().map(|n| p(n)).collect(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Kind {
    GameStart,
    ApiProcess,
    Ipc,
    Stub,
}

async fn serve_connection(kind: Kind, path: Arc<str>, pipe: NamedPipeServer, state: Arc<AppState>) {
    tracing::debug!(pipe = %path, "client connected");
    let r = match kind {
        Kind::GameStart => handler::handle_game_start(pipe, state).await,
        Kind::ApiProcess => handler::handle_api_process(pipe, state).await,
        Kind::Ipc => handler::handle_ipc(pipe, state).await,
        Kind::Stub => handler::handle_stub(path.to_string(), pipe).await,
    };
    match r {
        Ok(()) => tracing::debug!(pipe = %path, "client disconnected"),
        Err(e) => tracing::info!(pipe = %path, error = %e, "connection ended with error"),
    }
}

/// Accept clients forever. A fresh instance is created the moment one is taken, so a client
/// arriving during a stage handoff never sees `ERROR_PIPE_BUSY`.
async fn accept_loop(kind: Kind, path: Arc<str>, mut server: NamedPipeServer, state: Arc<AppState>) -> io::Result<()> {
    loop {
        if let Err(e) = server.connect().await {
            tracing::warn!(pipe = %path, error = %e, "accept failed; recreating pipe instance");
            server = ServerOptions::new().create(&*path)?;
            continue;
        }
        let next = ServerOptions::new().create(&*path)?;
        let client = std::mem::replace(&mut server, next);
        tokio::spawn(serve_connection(kind, path.clone(), client, state.clone()));
    }
}

/// Serve the three Ubisoft pipes (plus stubs if asked) until `shutdown` becomes `true`.
/// Fails at once if any pipe already exists (e.g. the real launcher is running).
pub async fn serve_all(
    names: PipeNames,
    state: Arc<AppState>,
    mut shutdown: watch::Receiver<bool>,
    bind_stub_pipes: bool,
) -> io::Result<()> {
    let mut pipes = vec![(Kind::GameStart, names.game_start), (Kind::ApiProcess, names.api_process), (Kind::Ipc, names.ipc)];
    if bind_stub_pipes {
        pipes.extend(names.stubs.into_iter().map(|p| (Kind::Stub, p)));
    }

    let mut loops = JoinSet::new();
    for (kind, path) in pipes {
        let server = ServerOptions::new().first_pipe_instance(true).create(&path).map_err(|e| {
            io::Error::new(e.kind(), format!("cannot create {path}: {e} (is another launcher running?)"))
        })?;
        tracing::info!(pipe = %path, "listening");
        loops.spawn(accept_loop(kind, Arc::from(path), server, state.clone()));
    }

    loop {
        if *shutdown.borrow_and_update() {
            break;
        }
        tokio::select! {
            changed = shutdown.changed() => if changed.is_err() { break },
            Some(done) = loops.join_next() => {
                loops.abort_all();
                return match done {
                    Ok(Err(e)) => Err(e),
                    Ok(Ok(())) => Ok(()),
                    Err(e) => Err(io::Error::other(e)),
                };
            }
        }
    }
    loops.abort_all();
    Ok(())
}
