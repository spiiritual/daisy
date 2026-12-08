//! `daisy-daemon listen` end to end on unique pipe names: sessions, multi-stage games, prewarm, pause/resume for
//! `run`, stop, `--watch-pid`, and bad clients. (The repeated-cycle leak check is `tests/listen_stress.rs`.)

mod listen_common;

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use daisy_daemon::framing::write_frame;
use daisy_daemon::listen::{self, CtlCommand, ListenExit, Trigger};
use daisy_daemon::proto::*;
use listen_common::*;
use tokio::net::windows::named_pipe::ServerOptions;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const UNO: u32 = 3352;
const LONG: Duration = Duration::from_secs(10);

type Listener = JoinHandle<std::io::Result<ListenExit>>;

async fn start(factory: Arc<FakeSessions>, watch_pid: Option<u32>) -> (daisy_daemon::pipes::PipeNames, String, Listener) {
    let (names, ctl) = unique_names();
    let task = tokio::spawn(listen::listen(config(&names, &ctl), factory, watch_pid));
    wait_status(&ctl, "dormant", LONG).await;
    (names, ctl, task)
}

/// `stop` while dormant (or paused): the listener ends at once.
async fn stop(ctl: &str, task: Listener) {
    assert_eq!(listen_common::ctl(ctl, CtlCommand::Stop).await.as_deref(), Some("ok"));
    assert_eq!(timeout(LONG, task).await.expect("listen returns on stop").unwrap().unwrap(), ListenExit::Stopped);
    assert_eq!(status(ctl).await, "not running", "the control pipe is gone");
}

/// A long-lived child process to pause on or watch (killed by the test).
fn child() -> std::process::Child {
    std::process::Command::new("cmd.exe")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_game_connecting_starts_a_session_that_ends_when_it_is_gone() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;
    assert_eq!(factory.started(), 0, "nothing is built while dormant");

    let (ipc, init) = game_init(&names, UNO, 4242).await;
    assert_eq!((init.result, init.ticket.as_str(), init.product_id), (1, "FAKE_TICKET", UNO), "the peeked InitReq was served");
    assert_eq!(factory.last_request(), listen::SessionRequest { product_id: UNO, account: None, trigger: Trigger::Game });
    assert_eq!(status(&ctl).await, format!("active {UNO}"));
    // More requests on the same connection go on normally.
    let mut ipc = ipc;
    send(&mut ipc, &IpcReq { product: Some(ProductReq { header: Some(ReqHeader { req_id: 7 }) }), ..Default::default() }).await;
    assert!(recv::<IpcRsp>(&mut ipc).await.product.is_some());

    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;
    assert_eq!(factory.live_states(), 0, "the session state is dropped at teardown");
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_game_pipe_can_open_a_session() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;

    // uplay_api_process
    let mut api = connect(&names.api_process).await;
    send(&mut api, &ApiProcessIn { register: Some(ProcessRegIn { product_id: 1843, pid: 1, api_version: 1, unknown5: 1 }) }).await;
    assert_eq!(recv::<ApiProcessOut>(&mut api).await, ApiProcessOut::registered(OverlayInjectionMethod::Sdk));
    assert_eq!(factory.last_request().trigger, Trigger::Game);
    drop(api);
    wait_status(&ctl, "dormant", LONG).await;

    // game_start (the UbisoftGameLauncher path); no product: Siege, as in launcher mode.
    let mut gs = connect(&names.game_start).await;
    send(&mut gs, &GameStartIn { request: Some(GameStartRequest { info: Some(GameStartInfo::default()) }) }).await;
    let _ = recv::<GameStartOut>(&mut gs).await;
    assert_eq!(factory.last_request(), listen::SessionRequest { product_id: SIEGE_PRODUCT_ID, account: None, trigger: Trigger::GameStart });
    drop(gs);
    wait_status(&ctl, "dormant", LONG).await;

    // uplay_aux (Denuvo); no provider in the fake session, but the session opens and answers.
    let mut aux = connect(&names.aux).await;
    let req = daisy_daemon::uplay_aux::Req {
        request_id: Some(1),
        init_req: Some(daisy_daemon::uplay_aux::InitReq { uplay_id: UNO, dev_args: None }),
        activate_req: None,
    };
    send(&mut aux, &req).await;
    let _ = recv::<daisy_daemon::uplay_aux::Rsp>(&mut aux).await;
    assert_eq!(factory.last_request().product_id, UNO);
    drop(aux);
    wait_status(&ctl, "dormant", LONG).await;
    assert_eq!((factory.started(), factory.live_states()), (3, 0));
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_multi_stage_game_keeps_one_session_across_its_stage_gaps() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;
    // Stage 1, then a gap shorter than the grace, then stage 2 (a new process) and stage 3.
    for pid in [100, 200, 300] {
        let (ipc, init) = game_init(&names, SIEGE_PRODUCT_ID, pid).await;
        assert_eq!(init.ticket, "FAKE_TICKET");
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(ipc);
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(status(&ctl).await, format!("active {SIEGE_PRODUCT_ID}"), "stage {pid}: still the same session");
    }
    assert_eq!(factory.started(), 1, "one session for every stage");
    wait_status(&ctl, "dormant", LONG).await;
    assert_eq!(factory.live_states(), 0);
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prewarm_signs_in_ahead_and_falls_back_to_dormant() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;

    // No game comes: back to dormant after prewarm_timeout.
    let req = CtlCommand::Prewarm { product_id: SIEGE_PRODUCT_ID, account: Some("Bob".into()) };
    assert_eq!(listen_common::ctl(&ctl, req.clone()).await.as_deref(), Some("ok"));
    assert_eq!(factory.last_request(), listen::SessionRequest { product_id: SIEGE_PRODUCT_ID, account: Some("Bob".into()), trigger: Trigger::Prewarm });
    assert_eq!(status(&ctl).await, format!("active {SIEGE_PRODUCT_ID}"));
    assert!(listen_common::ctl(&ctl, req.clone()).await.unwrap().starts_with("busy"), "one session at a time");
    wait_status(&ctl, "dormant", LONG).await;
    assert_eq!((factory.started(), factory.live_states()), (1, 0));

    // The game comes in time: it uses the prewarmed session (no second sign-in).
    assert_eq!(listen_common::ctl(&ctl, req).await.as_deref(), Some("ok"));
    let (ipc, init) = game_init(&names, SIEGE_PRODUCT_ID, 7).await;
    assert_eq!(init.ticket, "FAKE_TICKET");
    assert_eq!(factory.started(), 2, "served by the prewarmed session");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(status(&ctl).await, format!("active {SIEGE_PRODUCT_ID}"), "a claimed session no longer times out");
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;

    // A different game comes: the prewarmed session is replaced by one for that game.
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Prewarm { product_id: SIEGE_PRODUCT_ID, account: None }).await.as_deref(), Some("ok"));
    let (ipc, init) = game_init(&names, UNO, 8).await;
    assert_eq!(init.product_id, UNO);
    assert_eq!(factory.started(), 4);
    assert_eq!(factory.last_request(), listen::SessionRequest { product_id: UNO, account: None, trigger: Trigger::Game });
    assert_eq!(status(&ctl).await, format!("active {UNO}"));
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;
    assert_eq!(factory.live_states(), 0);
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_hands_the_pipes_to_run_until_it_exits() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;

    let mut run = child();
    let pid = run.id();
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid }).await.as_deref(), Some("ok paused"));
    assert_eq!(status(&ctl).await, format!("paused {pid}"));
    // `run` can bind the game pipes now (first instance: nobody else has them).
    let taken = ServerOptions::new().first_pipe_instance(true).create(&names.ipc).expect("the listener let go of uplay_ipc");
    assert!(listen_common::ctl(&ctl, CtlCommand::Prewarm { product_id: UNO, account: None }).await.unwrap().starts_with("busy"));

    // `run` exits (here: is killed) while its pipe is still open; the listener keeps retrying (answering control
    // requests meanwhile) until it is free, however long that takes.
    run.kill().unwrap();
    run.wait().unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(status(&ctl).await, "paused", "still waiting for the pipes");
    drop(taken);
    wait_status(&ctl, "dormant", LONG).await;
    let (ipc, _) = game_init(&names, UNO, 1).await;
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;

    // `resume` takes them back without waiting for the process.
    let mut run = child();
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: run.id() }).await.as_deref(), Some("ok paused"));
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Resume { pid: None }).await.as_deref(), Some("ok"));
    wait_status(&ctl, "dormant", LONG).await;
    run.kill().unwrap();
    run.wait().unwrap();

    // A pid that is already gone: back at once.
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid }).await.as_deref(), Some("ok paused"));
    wait_status(&ctl, "dormant", LONG).await;

    // During a game session the pipes can't be given up.
    let (ipc, _) = game_init(&names, UNO, 2).await;
    assert!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: std::process::id() }).await.unwrap().starts_with("busy"));
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nested_pauses_hold_the_pipes_until_every_pauser_is_gone() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;
    let (mut a, mut b, mut c) = (child(), child(), child());
    let (pa, pb, pc) = (a.id(), b.id(), c.id());
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: pa }).await.as_deref(), Some("ok paused"));
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: pb }).await.as_deref(), Some("ok paused"));
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: pa }).await.as_deref(), Some("ok paused"), "again: counted once");
    let mut both = [pa, pb];
    both.sort_unstable();
    assert_eq!(status(&ctl).await, format!("paused {},{}", both[0], both[1]));

    // The first `run` exits: still paused for the second.
    a.kill().unwrap();
    a.wait().unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(status(&ctl).await, format!("paused {pb}"));
    assert!(ServerOptions::new().first_pipe_instance(true).create(&names.ipc).is_ok(), "the pipes stay released");

    // A third joins; `resume <pid>` drops one share; the last exit brings the pipes back.
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: pc }).await.as_deref(), Some("ok paused"));
    assert!(listen_common::ctl(&ctl, CtlCommand::Resume { pid: Some(pa) }).await.unwrap().starts_with("err"), "not a pauser any more");
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Resume { pid: Some(pc) }).await.as_deref(), Some("ok"));
    assert_eq!(status(&ctl).await, format!("paused {pb}"));
    b.kill().unwrap();
    b.wait().unwrap();
    wait_status(&ctl, "dormant", LONG).await;
    let (ipc, _) = game_init(&names, UNO, 1).await;
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;
    c.kill().unwrap();
    c.wait().unwrap();
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pause_pre_empts_an_unclaimed_prewarm_but_not_a_game() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Prewarm { product_id: UNO, account: None }).await.as_deref(), Some("ok"));
    let mut run = child();
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: run.id() }).await.as_deref(), Some("ok paused"));
    assert_eq!(factory.live_states(), 0, "the prewarmed session is gone");
    assert!(ServerOptions::new().first_pipe_instance(true).create(&names.ipc).is_ok(), "the pipes are released for run");
    run.kill().unwrap();
    run.wait().unwrap();
    wait_status(&ctl, "dormant", LONG).await;

    // A prewarm a game has claimed is a game session: busy.
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Prewarm { product_id: UNO, account: None }).await.as_deref(), Some("ok"));
    let (ipc, _) = game_init(&names, UNO, 1).await;
    assert!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: std::process::id() }).await.unwrap().starts_with("busy"));
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_serves_only_its_own_product() {
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;
    let (ipc, _) = game_init(&names, UNO, 1).await;
    let mut b = [0u8; 1];

    // Another game's InitReq and process registration: dropped, not served with UNO's session.
    let mut other = connect(&names.ipc).await;
    send(&mut other, &init_req(SIEGE_PRODUCT_ID, 2)).await;
    assert_eq!(timeout(LONG, tokio::io::AsyncReadExt::read(&mut other, &mut b)).await.unwrap().unwrap_or(0), 0, "dropped");
    let mut api = connect(&names.api_process).await;
    send(&mut api, &ApiProcessIn { register: Some(ProcessRegIn { product_id: SIEGE_PRODUCT_ID, pid: 2, api_version: 1, unknown5: 1 }) }).await;
    assert_eq!(timeout(LONG, tokio::io::AsyncReadExt::read(&mut api, &mut b)).await.unwrap().unwrap_or(0), 0, "dropped");

    // Its own product, and requests that name none, are served.
    let (second, init) = game_init(&names, UNO, 3).await;
    assert_eq!(init.product_id, UNO);
    let mut plain = connect(&names.ipc).await;
    send(&mut plain, &IpcReq { product: Some(ProductReq { header: Some(ReqHeader { req_id: 9 }) }), ..Default::default() }).await;
    assert!(recv::<IpcRsp>(&mut plain).await.product.is_some());
    // uplay_aux may activate another uplay id: served.
    let mut aux = connect(&names.aux).await;
    let req = daisy_daemon::uplay_aux::Req {
        request_id: Some(1),
        init_req: Some(daisy_daemon::uplay_aux::InitReq { uplay_id: 9999, dev_args: None }),
        activate_req: None,
    };
    send(&mut aux, &req).await;
    let _ = recv::<daisy_daemon::uplay_aux::Rsp>(&mut aux).await;
    assert_eq!(factory.started(), 1);
    drop((ipc, second, plain, aux));
    wait_status(&ctl, "dormant", LONG).await;
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn game_pipes_held_at_startup_are_waited_for_not_an_error() {
    let factory = FakeSessions::new(None);
    let (names, ctl) = unique_names();
    // Another process (a launcher, a `run`) has uplay_ipc.
    let held = ServerOptions::new().first_pipe_instance(true).create(&names.ipc).unwrap();
    let mut task = tokio::spawn(listen::listen(config(&names, &ctl), factory.clone(), None));
    wait_status(&ctl, "paused", LONG).await;
    assert!(timeout(Duration::from_millis(300), &mut task).await.is_err(), "still running, not exited with an error");
    // Freed: the listener takes the pipes and serves games.
    drop(held);
    wait_status(&ctl, "dormant", LONG).await;
    let (ipc, init) = game_init(&names, UNO, 1).await;
    assert_eq!(init.result, 1);
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;
    stop(&ctl, task).await;

    // `stop` while still waiting ends it at once.
    let (names, ctl) = unique_names();
    let held = ServerOptions::new().first_pipe_instance(true).create(&names.game_start).unwrap();
    let task = tokio::spawn(listen::listen(config(&names, &ctl), FakeSessions::new(None), None));
    wait_status(&ctl, "paused", LONG).await;
    stop(&ctl, task).await;
    drop(held);
}

fn aux_init(uplay_id: u32) -> daisy_daemon::uplay_aux::Req {
    daisy_daemon::uplay_aux::Req {
        request_id: Some(1),
        init_req: Some(daisy_daemon::uplay_aux::InitReq { uplay_id, dev_args: None }),
        activate_req: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_uplay_aux_opened_is_provisional_until_the_game_names_its_product() {
    const AUX_ID: u32 = 9999;
    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;

    // uplay_aux first, naming another uplay id than the game's: a session opens for it…
    let mut aux = connect(&names.aux).await;
    send(&mut aux, &aux_init(AUX_ID)).await;
    let _ = recv::<daisy_daemon::uplay_aux::Rsp>(&mut aux).await;
    assert_eq!(status(&ctl).await, format!("active {AUX_ID}"));
    // …but the game's own InitReq is not dropped as another game's: the session is replaced by one for it.
    let (ipc, init) = game_init(&names, UNO, 1).await;
    assert_eq!((init.result, init.product_id), (1, UNO), "the game's InitReq was served");
    assert_eq!(factory.started(), 2);
    assert_eq!(factory.last_request(), listen::SessionRequest { product_id: UNO, account: None, trigger: Trigger::Game });
    assert_eq!(status(&ctl).await, format!("active {UNO}"));
    // From then on it is the game's session: uplay_aux is served in it, other games are not.
    let mut aux = connect(&names.aux).await;
    send(&mut aux, &aux_init(AUX_ID)).await;
    let _ = recv::<daisy_daemon::uplay_aux::Rsp>(&mut aux).await;
    let mut other = connect(&names.ipc).await;
    send(&mut other, &init_req(SIEGE_PRODUCT_ID, 2)).await;
    let mut b = [0u8; 1];
    assert_eq!(timeout(LONG, tokio::io::AsyncReadExt::read(&mut other, &mut b)).await.unwrap().unwrap_or(0), 0, "dropped");
    assert_eq!((factory.started(), status(&ctl).await), (2, format!("active {UNO}")));
    drop((ipc, aux));
    wait_status(&ctl, "dormant", LONG).await;

    // uplay_aux first naming the game's own product: the game's InitReq confirms that session (no second one).
    let mut aux = connect(&names.aux).await;
    send(&mut aux, &aux_init(UNO)).await;
    let _ = recv::<daisy_daemon::uplay_aux::Rsp>(&mut aux).await;
    let (ipc, init) = game_init(&names, UNO, 3).await;
    assert_eq!(init.product_id, UNO);
    assert_eq!(factory.started(), 3, "the session uplay_aux opened serves the game");
    // Confirmed: another game is now dropped.
    let mut other = connect(&names.api_process).await;
    send(&mut other, &ApiProcessIn { register: Some(ProcessRegIn { product_id: SIEGE_PRODUCT_ID, pid: 4, api_version: 1, unknown5: 1 }) }).await;
    assert_eq!(timeout(LONG, tokio::io::AsyncReadExt::read(&mut other, &mut b)).await.unwrap().unwrap_or(0), 0, "dropped");
    assert_eq!(factory.started(), 3);
    drop((ipc, aux));
    wait_status(&ctl, "dormant", LONG).await;
    assert_eq!(factory.live_states(), 0);
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_ends_the_listener_dormant_active_or_paused() {
    // Dormant.
    let factory = FakeSessions::new(None);
    let (_, ctl, task) = start(factory.clone(), None).await;
    stop(&ctl, task).await;
    // `--stop` with nothing running: no listener, no error.
    assert_eq!(listen::send_ctl(&ctl, &CtlCommand::Stop, Duration::from_secs(1)).await.unwrap(), None);

    // During a game, `stop` never pulls its pipes: the listener ends once the game is gone.
    let (names, ctl) = unique_names();
    let overlay = FakeOverlay::new(&names.control);
    let factory = FakeSessions::new(Some(overlay.clone()));
    let mut task = tokio::spawn(listen::listen(config(&names, &ctl), factory.clone(), None));
    wait_status(&ctl, "dormant", LONG).await;
    let (stage1, _) = game_init(&names, UNO, 3).await;
    eventually("daisy-app started", LONG, || overlay.launches.load(Ordering::SeqCst) == 1).await;
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Stop).await.as_deref(), Some("ok stopping after session"));
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Stop).await.as_deref(), Some("ok stopping after session"), "again: same");
    assert!(timeout(Duration::from_millis(500), &mut task).await.is_err(), "the game is still running");
    assert_eq!(status(&ctl).await, format!("active {UNO}"));
    // The game keeps being served: another stage connects to the same session.
    let (stage2, init) = game_init(&names, UNO, 4).await;
    assert_eq!(init.ticket, "FAKE_TICKET");
    drop((stage1, stage2));
    assert_eq!(timeout(LONG, task).await.unwrap().unwrap().unwrap(), ListenExit::Stopped);
    assert_eq!(status(&ctl).await, "not running");
    assert_eq!((factory.started(), factory.live_states()), (1, 0));
    assert_eq!(overlay.quit.load(Ordering::SeqCst), 1, "daisy-app quit on its own when its pipe closed");
    assert_eq!(overlay.killed.load(Ordering::SeqCst), 0, "not killed");

    // `stop now` (`--stop --now`): the session is torn down at once.
    let (names, ctl) = unique_names();
    let overlay = FakeOverlay::new(&names.control);
    let factory = FakeSessions::new(Some(overlay.clone()));
    let task = tokio::spawn(listen::listen(config(&names, &ctl), factory.clone(), None));
    wait_status(&ctl, "dormant", LONG).await;
    let (_ipc, _) = game_init(&names, UNO, 5).await;
    eventually("daisy-app started", LONG, || overlay.launches.load(Ordering::SeqCst) == 1).await;
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::StopNow).await.as_deref(), Some("ok"));
    assert_eq!(timeout(LONG, task).await.unwrap().unwrap().unwrap(), ListenExit::Stopped);
    assert_eq!(factory.live_states(), 0);
    assert_eq!((overlay.quit.load(Ordering::SeqCst), overlay.killed.load(Ordering::SeqCst)), (1, 0), "quit, not killed");

    // An unclaimed prewarm has no game to wait for: `stop` is immediate.
    let factory = FakeSessions::new(None);
    let (_, ctl, task) = start(factory.clone(), None).await;
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Prewarm { product_id: UNO, account: None }).await.as_deref(), Some("ok"));
    stop(&ctl, task).await;
    assert_eq!(factory.live_states(), 0);

    // Paused.
    let factory = FakeSessions::new(None);
    let (_, ctl, task) = start(factory, None).await;
    let mut run = child();
    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Pause { pid: run.id() }).await.as_deref(), Some("ok paused"));
    stop(&ctl, task).await;
    run.kill().unwrap();
    run.wait().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_watched_process_ends_the_listener_after_its_game() {
    // Dormant: at once.
    let mut steam = child();
    let factory = FakeSessions::new(None);
    let (_, ctl, task) = start(factory.clone(), Some(steam.id())).await;
    steam.kill().unwrap();
    steam.wait().unwrap();
    assert_eq!(timeout(LONG, task).await.unwrap().unwrap().unwrap(), ListenExit::WatchedProcessExited);
    assert_eq!(status(&ctl).await, "not running");

    // Active: the game finishes first.
    let mut steam = child();
    let factory = FakeSessions::new(None);
    let (names, ctl, mut task) = start(factory.clone(), Some(steam.id())).await;
    let (ipc, _) = game_init(&names, SIEGE_PRODUCT_ID, 9).await;
    steam.kill().unwrap();
    steam.wait().unwrap();
    assert!(timeout(Duration::from_millis(500), &mut task).await.is_err(), "the game is still running");
    assert_eq!(status(&ctl).await, format!("active {SIEGE_PRODUCT_ID}"));
    // A second stage still connects to the same session.
    let (ipc2, _) = game_init(&names, SIEGE_PRODUCT_ID, 10).await;
    drop(ipc);
    drop(ipc2);
    assert_eq!(timeout(LONG, task).await.unwrap().unwrap().unwrap(), ListenExit::WatchedProcessExited);
    assert_eq!(factory.live_states(), 0);

    // A pid that doesn't exist: exits at once.
    let (names, ctl) = unique_names();
    let r = timeout(LONG, listen::listen(config(&names, &ctl), FakeSessions::new(None), Some(steam.id()))).await.unwrap().unwrap();
    assert_eq!(r, ListenExit::WatchedProcessExited);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bad_clients_and_a_failing_session_leave_it_dormant() {
    let mut f = FakeSessions::new(None);
    Arc::get_mut(&mut f).unwrap().panic_on = Some(666);
    let factory = f;
    let (names, ctl, task) = start(factory.clone(), None).await;

    // Garbage instead of a request.
    let mut c = connect(&names.ipc).await;
    write_frame(&mut c, &[0xff, 0xff, 0xff, 0x01]).await.unwrap();
    let mut b = [0u8; 1];
    let n = timeout(LONG, tokio::io::AsyncReadExt::read(&mut c, &mut b)).await.unwrap().unwrap_or(0);
    assert_eq!(n, 0, "dropped");
    // A request that names no product.
    let mut c = connect(&names.ipc).await;
    send(&mut c, &IpcReq::default()).await;
    assert_eq!(timeout(LONG, tokio::io::AsyncReadExt::read(&mut c, &mut b)).await.unwrap().unwrap_or(0), 0);
    // A client that never says anything (dropped after peek_timeout), and one that leaves at once.
    let silent = connect(&names.api_process).await;
    drop(connect(&names.aux).await);
    // An oversized length prefix.
    let mut c = connect(&names.game_start).await;
    tokio::io::AsyncWriteExt::write_all(&mut c, &u32::MAX.to_be_bytes()).await.unwrap();
    // A session that can't be built (the factory panics).
    let mut c2 = connect(&names.ipc).await;
    send(&mut c2, &init_req(666, 1)).await;
    assert_eq!(timeout(LONG, tokio::io::AsyncReadExt::read(&mut c2, &mut b)).await.unwrap().unwrap_or(0), 0);
    tokio::time::sleep(Duration::from_millis(700)).await;
    drop((silent, c));
    assert_eq!(status(&ctl).await, "dormant");
    assert_eq!(factory.started(), 0);

    // Bad control requests get an error line; the listener carries on.
    assert!(listen_common::ctl(&ctl, CtlCommand::Status).await.is_some());
    let mut raw = connect(&ctl).await;
    tokio::io::AsyncWriteExt::write_all(&mut raw, b"reboot now\n").await.unwrap();
    let mut line = String::new();
    tokio::io::AsyncBufReadExt::read_line(&mut tokio::io::BufReader::new(&mut raw), &mut line).await.unwrap();
    assert!(line.starts_with("err "), "{line:?}");

    // Then a real game is served.
    let (ipc, init) = game_init(&names, UNO, 1).await;
    assert_eq!(init.result, 1);
    drop(ipc);
    wait_status(&ctl, "dormant", LONG).await;
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_overlay_runs_only_during_a_session_and_quits_cleanly() {
    let (names, ctl) = unique_names();
    let overlay = FakeOverlay::new(&names.control);
    let factory = FakeSessions::new(Some(overlay.clone()));
    let task = tokio::spawn(listen::listen(config(&names, &ctl), factory.clone(), None));
    wait_status(&ctl, "dormant", LONG).await;
    assert!(ServerOptions::new().first_pipe_instance(true).create(&names.control).is_ok(), "no daisy-app control pipe while dormant");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(overlay.launches.load(Ordering::SeqCst), 0, "never started while dormant");

    for round in 1..=2u32 {
        let (ipc, _) = game_init(&names, UNO, round).await;
        eventually("daisy-app started", LONG, || overlay.launches.load(Ordering::SeqCst) == round).await;
        drop(ipc);
        wait_status(&ctl, "dormant", LONG).await;
        assert_eq!(overlay.quit.load(Ordering::SeqCst), round, "round {round}: daisy-app quit when its pipe closed");
        assert_eq!(overlay.killed.load(Ordering::SeqCst), 0, "round {round}: never killed");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(overlay.launches.load(Ordering::SeqCst), 2, "none after the session");
    stop(&ctl, task).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_in_game_overlay_pipe_lives_only_for_the_session() {
    use daisy_daemon::framing::read_frame;
    use daisy_daemon::overlay::SharedSurface;
    use daisy_daemon::overlay_proto::{Req, StartReq, Upstream};
    use prost::Message;
    use tokio::net::windows::named_pipe::ClientOptions;

    let factory = FakeSessions::new(None);
    let (names, ctl, task) = start(factory.clone(), None).await;
    assert!(ServerOptions::new().first_pipe_instance(true).create(&names.overlay).is_ok(), "no overlay pipe while dormant");

    for round in 1..=2u32 {
        // The game's real order: it registers on uplay_api_process, then overlay64.dll connects (once, no retry),
        // then InitReq goes out on uplay_ipc.
        let mut api = connect(&names.api_process).await;
        let reg = ApiProcessIn { register: Some(ProcessRegIn { product_id: UNO, pid: round, api_version: 1, unknown5: 1 }) };
        send(&mut api, &reg).await;
        assert_eq!(recv::<ApiProcessOut>(&mut api).await, ApiProcessOut::registered(OverlayInjectionMethod::Sdk));
        let mut dll = ClientOptions::new().open(&names.overlay).expect("the overlay pipe is up before the game's InitReq");
        let (ipc, init) = game_init(&names, UNO, round).await;
        assert_eq!(init.result, 1);

        let start = Upstream { req: Some(Req { start: Some(StartReq { width: 16, height: 8, pid: round }), ..Default::default() }) };
        write_frame(&mut dll, &start.encode_to_vec()).await.unwrap();
        let rsp = timeout(LONG, read_frame(&mut dll)).await.unwrap().unwrap().unwrap();
        let rsp = daisy_daemon::overlay_proto::Downstream::decode(rsp.as_slice()).unwrap();
        let ok = rsp.rsp.and_then(|r| r.start).and_then(|s| s.success).expect("StartSuccessRsp");
        drop(SharedSurface::open(&ok.shared_memory_name, &ok.shared_memory_mutex_name, 16, 8).expect("the surface exists"));

        // The game goes; the DLL's connection is still open (it is not a game connection: it can't hold the session).
        drop((api, ipc));
        wait_status(&ctl, "dormant", LONG).await;
        // Teardown closed it, unmapped the surface and dropped the session state: nothing is left behind.
        // (Pushes sent after StartSuccessRsp, e.g. the arrow cursor, may still be queued; drain them to EOF.)
        timeout(LONG, async {
            while let Ok(Some(_)) = read_frame(&mut dll).await {}
        })
        .await
        .unwrap_or_else(|_| panic!("round {round}: the DLL's pipe was not closed"));
        assert!(SharedSurface::open(&ok.shared_memory_name, &ok.shared_memory_mutex_name, 16, 8).is_err(), "round {round}: surface freed");
        assert_eq!(factory.live_states(), 0, "round {round}: no session state kept alive");
        assert!(ServerOptions::new().first_pipe_instance(true).create(&names.overlay).is_ok(), "round {round}: overlay pipe gone");
    }
    stop(&ctl, task).await;
}

#[test]
fn one_listener_per_session() {
    let Some(first) = listen::claim_instance().unwrap() else {
        eprintln!("a real listener is running on this machine; skipping");
        return;
    };
    assert!(listen::claim_instance().unwrap().is_none(), "a second listener exits");
    drop(first);
    assert!(listen::claim_instance().unwrap().is_some(), "free again once the first is gone");
}
