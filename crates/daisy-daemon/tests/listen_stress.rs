//! The listener's 90-day promise, sped up: many dormant → active → teardown cycles (each a multi-stage game with an
//! overlay), after which tasks, Win32 handles and session state are back at the dormant baseline, and a dormant
//! listener burns no CPU. Alone in its own test binary, so process-wide counts aren't disturbed by other tests.

mod listen_common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use daisy_daemon::listen::{self, CtlCommand, ListenExit};
use daisy_daemon::proto::SIEGE_PRODUCT_ID;
use listen_common::*;
use tokio::time::timeout;

const CYCLES: u32 = 12;
const LONG: Duration = Duration::from_secs(10);

fn handle_count() -> u32 {
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    let mut n = 0u32;
    // SAFETY: the pseudo-handle of our own process and a valid out-pointer.
    assert_ne!(unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) }, 0);
    n
}

/// User + kernel CPU time of this process, in 100 ns units.
fn cpu_time() -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = || FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z(), z(), z(), z());
    // SAFETY: our own process's pseudo-handle and valid out-pointers.
    assert_ne!(unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) }, 0);
    let t = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
    t(k) + t(u)
}

fn alive_tasks() -> usize {
    tokio::runtime::Handle::current().metrics().num_alive_tasks()
}

/// Wait for the task count to settle (control-request tasks finishing) and return it.
async fn settled_tasks() -> usize {
    let mut last = alive_tasks();
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let now = alive_tasks();
        if now == last {
            return now;
        }
        last = now;
    }
    last
}

/// One game: two stages (the second while the first is still up, as Siege does), the overlay started and quitting,
/// then gone; back to dormant.
async fn one_game(names: &daisy_daemon::pipes::PipeNames, ctl: &str, overlay: &FakeOverlay, round: u32) {
    let (stage1, init) = game_init(names, SIEGE_PRODUCT_ID, 1000 + round).await;
    assert_eq!(init.ticket, "FAKE_TICKET");
    eventually("daisy-app started", LONG, || overlay.launches.load(Ordering::SeqCst) == round).await;
    let (stage2, _) = game_init(names, SIEGE_PRODUCT_ID, 2000 + round).await;
    drop(stage1);
    tokio::time::sleep(Duration::from_millis(100)).await;
    drop(stage2);
    wait_status(ctl, "dormant", LONG).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeated_sessions_return_to_the_dormant_baseline() {
    let (names, ctl) = unique_names();
    let overlay = FakeOverlay::new(&names.control);
    let factory = FakeSessions::new(Some(overlay.clone()));
    let task = tokio::spawn(listen::listen(config(&names, &ctl), factory.clone(), None));
    wait_status(&ctl, "dormant", LONG).await;

    // A first cycle warms up whatever is allocated once per process (IOCP threads, lazy statics).
    one_game(&names, &ctl, &overlay, 1).await;
    assert_eq!(factory.live_states(), 0, "the warm-up session's AppState is gone (no strong reference left)");
    let base_tasks = settled_tasks().await;
    let base_handles = handle_count();

    for round in 2..=CYCLES {
        one_game(&names, &ctl, &overlay, round).await;
        assert_eq!(factory.live_states(), 0, "round {round}: every session's AppState is gone (Weak strong_count 0)");
        assert_eq!(settled_tasks().await, base_tasks, "round {round}: tasks back at the dormant baseline");
    }
    let handles = handle_count();
    eprintln!("dormant baseline: {base_tasks} tasks, {base_handles} handles; after {CYCLES} cycles: {} tasks, {handles} handles", alive_tasks());
    // A couple of handles of slack: the OS may cache a thread or event between snapshots; a leak grows with cycles.
    assert!(handles <= base_handles + 3, "handles grew from {base_handles} to {handles} over {} cycles", CYCLES - 1);
    assert_eq!(factory.started(), CYCLES as usize);
    assert_eq!(overlay.launches.load(Ordering::SeqCst), CYCLES);
    assert_eq!(overlay.quit.load(Ordering::SeqCst), CYCLES, "daisy-app quit on its own every time");
    assert_eq!(overlay.killed.load(Ordering::SeqCst), 0, "never killed");

    // Dormant: blocked in OS waits, no polling. Over 2 s the whole process should use (almost) no CPU.
    let (cpu0, t0) = (cpu_time(), std::time::Instant::now());
    tokio::time::sleep(Duration::from_secs(2)).await;
    let cpu_ms = (cpu_time() - cpu0) / 10_000;
    eprintln!("dormant for {} ms: {cpu_ms} ms of CPU", t0.elapsed().as_millis());
    assert!(cpu_ms <= 30, "a dormant listener used {cpu_ms} ms of CPU in 2 s");
    assert_eq!(overlay.launches.load(Ordering::SeqCst), CYCLES, "no daisy-app while dormant");

    assert_eq!(listen_common::ctl(&ctl, CtlCommand::Stop).await.as_deref(), Some("ok"));
    assert_eq!(timeout(LONG, task).await.unwrap().unwrap().unwrap(), ListenExit::Stopped);
}
