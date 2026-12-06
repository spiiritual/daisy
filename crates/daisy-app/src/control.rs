//! Control pipe client: connects to `daisy-daemon`, forwards [`DaemonEvent`]s to the UI and [`UiCommand`]s to the
//! daemon, and reconnects forever (every [`RETRY_INTERVAL`]) so either side can be (re)started at any time.

use std::time::Duration;

use daisy_ipc::{DaemonEvent, UiCommand};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::sync::mpsc::{error::TryRecvError, UnboundedReceiver, UnboundedSender};

pub const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Environment variable that overrides the control pipe path (for tests / running against a fake daemon).
pub const PIPE_ENV: &str = "DAISY_CONTROL_PIPE";

/// What the client reports to the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlMsg {
    Connected,
    Disconnected,
    Event(DaemonEvent),
}

/// The pipe to connect to: `$DAISY_CONTROL_PIPE`, else `daisy_ipc::control_pipe_name(<our session id>)`.
pub fn resolve_pipe_name() -> String {
    match std::env::var(PIPE_ENV) {
        Ok(p) if !p.trim().is_empty() => p,
        _ => daisy_ipc::control_pipe_name(crate::win32::current_session_id()),
    }
}

/// Run until the UI goes away (`events` closed) or stops sending commands (`commands` closed).
///
/// The last `SetOverlayOpen` the UI asked for is remembered: the daemon forgets it when we disconnect (and tells the
/// game the overlay is hidden), so after a reconnect we re-send `SetOverlayOpen { open: true }` if it is still up.
/// Likewise the last `SetPresence` is re-sent on every connect (a restarted daemon starts out `Online`). Commands
/// sent while disconnected are otherwise dropped (`RequestSnapshot` / `RefreshFriends` are moot: every connect gets a
/// snapshot).
pub async fn run(pipe_name: String, events: UnboundedSender<ControlMsg>, mut commands: UnboundedReceiver<UiCommand>) {
    let mut overlay_open = false;
    let mut presence = None;
    let mut waiting_logged = false;
    loop {
        let pipe = match ClientOptions::new().open(&pipe_name) {
            Ok(p) => p,
            Err(e) => {
                if !waiting_logged {
                    tracing::info!(pipe = %pipe_name, error = %e, "waiting for daisy-daemon");
                    waiting_logged = true;
                }
                tokio::time::sleep(RETRY_INTERVAL).await;
                // Keep up with what the UI wants while we wait.
                loop {
                    match commands.try_recv() {
                        Ok(UiCommand::SetOverlayOpen { open }) => overlay_open = open,
                        Ok(UiCommand::SetPresence { status }) => presence = Some(status),
                        Ok(UiCommand::RequestSnapshot | UiCommand::RefreshFriends) => {}
                        Err(TryRecvError::Empty) => break,
                        Err(TryRecvError::Disconnected) => return,
                    }
                }
                continue;
            }
        };
        waiting_logged = false;
        tracing::info!(pipe = %pipe_name, "connected to daisy-daemon");
        if events.send(ControlMsg::Connected).is_err() {
            return;
        }

        let (read_half, mut write_half) = tokio::io::split(pipe);
        let mut lines = BufReader::new(read_half).lines();

        let mut connected = true;
        if overlay_open {
            connected = send(&mut write_half, &UiCommand::SetOverlayOpen { open: true }).await;
        }
        if let (true, Some(status)) = (connected, presence) {
            connected = send(&mut write_half, &UiCommand::SetPresence { status }).await;
        }

        while connected {
            tokio::select! {
                line = lines.next_line() => match line {
                    Ok(Some(line)) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        match daisy_ipc::from_line::<DaemonEvent>(&line) {
                            Ok(ev) => {
                                // Friends' names and ids stay out of the log: counts only.
                                match &ev {
                                    DaemonEvent::Snapshot { friends, requests, .. } | DaemonEvent::FriendsUpdated { friends, requests } => {
                                        tracing::debug!(friends = friends.len(), requests = requests.len(), "daemon event (friends)")
                                    }
                                    _ => tracing::debug!(?ev, "daemon event"),
                                }
                                if events.send(ControlMsg::Event(ev)).is_err() {
                                    return;
                                }
                            }
                            // Length only: the line may hold friends' names and ids.
                            Err(e) => tracing::warn!(error = %e, len = line.len(), "unparseable daemon event"),
                        }
                    }
                    Ok(None) => connected = false,
                    Err(e) => {
                        tracing::warn!(error = %e, "control pipe read failed");
                        connected = false;
                    }
                },
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else { return };
                    match cmd {
                        UiCommand::SetOverlayOpen { open } => overlay_open = open,
                        UiCommand::SetPresence { status } => presence = Some(status),
                        _ => {}
                    }
                    connected = send(&mut write_half, &cmd).await;
                }
            }
        }

        tracing::info!("disconnected from daisy-daemon; retrying every {:?}", RETRY_INTERVAL);
        if events.send(ControlMsg::Disconnected).is_err() {
            return;
        }
        tokio::time::sleep(RETRY_INTERVAL).await;
    }
}

async fn send<W: AsyncWriteExt + Unpin>(w: &mut W, cmd: &UiCommand) -> bool {
    let line = match daisy_ipc::to_line(cmd) {
        Ok(l) => l,
        Err(e) => {
            tracing::error!(error = %e, "failed to encode UiCommand");
            return true;
        }
    };
    match w.write_all(line.as_bytes()).await {
        Ok(()) => {
            tracing::debug!(?cmd, "sent UiCommand");
            true
        }
        Err(e) => {
            tracing::warn!(error = %e, "control pipe write failed");
            false
        }
    }
}

/// Run [`run`] on a dedicated thread with its own single-threaded tokio runtime (GPUI owns the main thread).
pub fn spawn(
    pipe_name: String,
    events: UnboundedSender<ControlMsg>,
    commands: UnboundedReceiver<UiCommand>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new().name("daisy-control".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().expect("tokio runtime");
        rt.block_on(run(pipe_name, events, commands));
    })
}
