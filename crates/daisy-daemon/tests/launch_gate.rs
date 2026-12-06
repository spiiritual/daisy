#![cfg(windows)]

use daisy_daemon::launch_gate::WaitEvent;

/// The `-gamelauncher_wait_handle` event: inheritable (the game starter gets it by value), unsignalled until `signal`,
/// and manual-reset (it stays signalled for the game starter's single wait).
#[test]
fn wait_event_is_inheritable_and_starts_unsignalled() {
    let event = WaitEvent::new().unwrap();
    assert_ne!(event.value(), 0);
    assert!(event.is_inheritable());
    assert!(!event.is_signaled());
    event.signal().unwrap();
    assert!(event.is_signaled());
    assert!(event.is_signaled(), "manual reset: a wait does not clear it");
}

/// A child process that inherited the handle sees it signalled too: what `UbisoftGameLauncher.exe` waits on.
#[test]
fn an_inheriting_child_is_released_by_the_signal() {
    use std::process::Command;
    use std::time::{Duration, Instant};

    let event = WaitEvent::new().unwrap();
    // A child that waits on the inherited handle by value and exits 0 once it is signalled (1 on timeout).
    let script = format!(
        "$h=[IntPtr]{}; $sig='[DllImport(\"kernel32.dll\")] public static extern uint WaitForSingleObject(IntPtr h, uint ms);'; \
         $k=Add-Type -MemberDefinition $sig -Name K -Namespace W -PassThru; exit [int]($k::WaitForSingleObject($h, 20000) -ne 0)",
        event.value()
    );
    let mut child = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &script]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(child.try_wait().unwrap().is_none(), "the child must still be waiting before the signal");
    event.signal().unwrap();
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "child never saw the signal");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "the child's wait ended on the signal, not a timeout");
}
