//! The control pipe client against a fake daemon: events in, commands out, and reconnect after the daemon restarts.

use std::time::Duration;

use daisy_app::control::{self, ControlMsg};
use daisy_ipc::{DaemonEvent, PresenceStatus, SessionSummary, UiCommand};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::time::timeout;

const T: Duration = Duration::from_secs(5);

/// Tests run in parallel in one process and `SystemTime` only ticks every 100 ns on Windows, so a counter keeps two
/// tests from picking the same name (the second `first_pipe_instance` create would fail with Access Denied).
fn unique_pipe() -> String {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    format!(r"\\.\pipe\daisy_app_test_{}_{n}_{nanos}", std::process::id())
}

async fn next(rx: &mut UnboundedReceiver<ControlMsg>) -> ControlMsg {
    timeout(T, rx.recv()).await.expect("timed out waiting for ControlMsg").expect("client hung up")
}

async fn read_cmd(lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<NamedPipeServer>>>) -> UiCommand {
    let line = timeout(T, lines.next_line()).await.expect("timed out waiting for command").unwrap().expect("eof");
    daisy_ipc::from_line(&line).unwrap()
}

#[tokio::test]
async fn forwards_events_and_commands_and_reconnects() {
    let name = unique_pipe();
    let (ev_tx, mut ev_rx) = unbounded_channel();
    let (cmd_tx, cmd_rx) = unbounded_channel();

    // Client first: it must wait (and keep retrying) until the "daemon" shows up.
    let client = tokio::spawn(control::run(name.clone(), ev_tx, cmd_rx));
    tokio::time::sleep(Duration::from_millis(300)).await;

    // --- first daemon instance ---
    let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    timeout(T, server.connect()).await.unwrap().unwrap();
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Connected);

    let (r, mut w) = tokio::io::split(server);
    let mut lines = BufReader::new(r).lines();
    let snap = DaemonEvent::Snapshot {
        session: Some(SessionSummary { profile_id: "p".into(), display_name: "Daisy".into(), username: "daisy".into() }),
        active_game_pids: vec![7084],
        product_id: 1843,
        overlay_open: false,
        friends: vec![],
        requests: vec![],
        presence: PresenceStatus::Online,
        pickers: vec![],
        invites: vec![],
    };
    w.write_all(daisy_ipc::to_line(&snap).unwrap().as_bytes()).await.unwrap();
    w.write_all(b"\r\nnot json\n").await.unwrap(); // blank and junk lines are skipped
    let req = DaemonEvent::OverlayShowRequested { section: 1, game_pid: Some(7084) };
    w.write_all(daisy_ipc::to_line(&req).unwrap().as_bytes()).await.unwrap();
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Event(snap));
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Event(req));

    cmd_tx.send(UiCommand::SetOverlayOpen { open: true }).unwrap();
    assert_eq!(read_cmd(&mut lines).await, UiCommand::SetOverlayOpen { open: true });

    // --- daemon restarts while the overlay is open ---
    drop(lines);
    drop(w);
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Disconnected);

    let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    timeout(T, server.connect()).await.unwrap().unwrap();
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Connected);
    let (r, _w) = tokio::io::split(server);
    let mut lines = BufReader::new(r).lines();
    // The client re-asserts that the overlay is still open.
    assert_eq!(read_cmd(&mut lines).await, UiCommand::SetOverlayOpen { open: true });

    // UI goes away → client exits.
    drop(cmd_tx);
    timeout(T, client).await.expect("client did not exit").unwrap();
}

#[tokio::test]
async fn commands_while_disconnected_only_keep_the_latest_overlay_state() {
    let name = unique_pipe();
    let (ev_tx, mut ev_rx) = unbounded_channel();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let client = tokio::spawn(control::run(name.clone(), ev_tx, cmd_rx));

    // Opened and closed again before any daemon exists: nothing to re-assert on connect.
    cmd_tx.send(UiCommand::SetOverlayOpen { open: true }).unwrap();
    cmd_tx.send(UiCommand::SetOverlayOpen { open: false }).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    timeout(T, server.connect()).await.unwrap().unwrap();
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Connected);
    let (r, _w) = tokio::io::split(server);
    let mut lines = BufReader::new(r).lines();

    cmd_tx.send(UiCommand::RequestSnapshot).unwrap();
    assert_eq!(read_cmd(&mut lines).await, UiCommand::RequestSnapshot, "no stale SetOverlayOpen before it");

    drop(ev_rx); // UI gone → client exits on its next event
    drop(cmd_tx);
    timeout(T, client).await.expect("client did not exit").unwrap();
}

#[tokio::test]
async fn the_last_presence_is_resent_on_every_connect() {
    let name = unique_pipe();
    let (ev_tx, mut ev_rx) = unbounded_channel();
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let client = tokio::spawn(control::run(name.clone(), ev_tx, cmd_rx));

    // Picked twice while no daemon exists (and a refresh, which is moot): only the last presence is sent.
    cmd_tx.send(UiCommand::SetPresence { status: PresenceStatus::Away }).unwrap();
    cmd_tx.send(UiCommand::RefreshFriends).unwrap();
    cmd_tx.send(UiCommand::SetPresence { status: PresenceStatus::Invisible }).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;

    let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    timeout(T, server.connect()).await.unwrap().unwrap();
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Connected);
    let (r, w) = tokio::io::split(server);
    let mut lines = BufReader::new(r).lines();
    assert_eq!(read_cmd(&mut lines).await, UiCommand::SetPresence { status: PresenceStatus::Invisible });

    // Changed while connected, then the daemon restarts: the new one is re-sent.
    cmd_tx.send(UiCommand::SetPresence { status: PresenceStatus::DoNotDisturb }).unwrap();
    assert_eq!(read_cmd(&mut lines).await, UiCommand::SetPresence { status: PresenceStatus::DoNotDisturb });
    cmd_tx.send(UiCommand::RefreshFriends).unwrap();
    assert_eq!(read_cmd(&mut lines).await, UiCommand::RefreshFriends);
    drop(lines);
    drop(w);
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Disconnected);

    let server = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    timeout(T, server.connect()).await.unwrap().unwrap();
    assert_eq!(next(&mut ev_rx).await, ControlMsg::Connected);
    let (r, _w) = tokio::io::split(server);
    let mut lines = BufReader::new(r).lines();
    assert_eq!(read_cmd(&mut lines).await, UiCommand::SetPresence { status: PresenceStatus::DoNotDisturb });

    drop(cmd_tx);
    timeout(T, client).await.expect("client did not exit").unwrap();
}
