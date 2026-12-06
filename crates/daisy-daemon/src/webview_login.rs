//! The one-time sign-in window for `daisy-daemon login`: Ubisoft's real login page in a WebView2 control (the
//! system's Microsoft Edge WebView2 Runtime; no browser is bundled, the loader is linked statically).
//!
//! The window watches the page's own `POST /v3/profiles/sessions` answers (`WebResourceResponseReceived`) and
//! closes itself as soon as one carries a sign-in. If the page reaches `connect.ubisoft.com/ready` without one having
//! been seen, the web app's stored login data is read instead. The browsing session is InPrivate (when the runtime
//! supports it) in a throwaway profile directory that is deleted afterwards, so no Ubisoft cookies or tickets stay on
//! disk. Parsing and every decision about what was captured live in [`crate::weblogin`], which is tested without a
//! window.
//!
//! Nothing here logs a ticket: only whether one was seen.

use std::cell::RefCell;
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    CoTaskMemPWSTR, CreateCoreWebView2ControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    ExecuteScriptCompletedHandler, NavigationCompletedEventHandler, WebResourceResponseReceivedEventHandler,
    WebResourceResponseViewGetContentCompletedHandler,
};
use windows::core::{w, Interface, HSTRING, PWSTR};
use windows::Win32::Foundation::{E_POINTER, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, IStream, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForSystem, SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetMessageW, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, ShowWindow, TranslateMessage, CW_USEDEFAULT, IDC_ARROW, MSG,
    SW_SHOW, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_SIZE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
};

use crate::weblogin::{self, WebLoginCapture};

/// Why the window couldn't be used. The message is meant for the person at the terminal.
#[derive(Debug)]
pub struct WebLoginError(String);

impl fmt::Display for WebLoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for WebLoginError {}

fn fail(what: &str, e: impl fmt::Display) -> WebLoginError {
    WebLoginError(format!("{what}: {e}"))
}

/// `HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)`: what creating the environment returns without a WebView2 Runtime.
const RUNTIME_MISSING: i32 = 0x8007_0002_u32 as i32;

thread_local! {
    /// The window's WebView2 controller, for resizing it with the window.
    static CONTROLLER: RefCell<Option<ICoreWebView2Controller>> = const { RefCell::new(None) };
}

extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            let controller = CONTROLLER.with(|c| c.borrow().clone());
            if let Some(c) = controller {
                let mut r = RECT::default();
                // SAFETY: `hwnd` is this window; the controller belongs to it.
                unsafe {
                    if GetClientRect(hwnd, &mut r).is_ok() {
                        let _ = c.SetBounds(r);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling for everything else (WM_CLOSE destroys the window).
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// A fresh profile directory under `%TEMP%`, deleted by [`remove_profile`].
fn profile_dir() -> PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    std::env::temp_dir().join(format!("daisy-login-{}-{nanos}", std::process::id()))
}

/// The browser processes let go of the profile shortly after the controller closes: retry for a few seconds.
fn remove_profile(dir: &Path) {
    for _ in 0..20 {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => std::thread::sleep(Duration::from_millis(250)),
        }
    }
    tracing::warn!(dir = %dir.display(), "could not delete the sign-in window's temporary profile");
}

fn create_environment(profile: &Path) -> Result<ICoreWebView2Environment, WebLoginError> {
    let (tx, rx) = mpsc::channel();
    let folder = HSTRING::from(profile.as_os_str());
    CreateCoreWebView2EnvironmentCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: valid folder string and completion handler; the loader copies what it keeps.
            unsafe { CreateCoreWebView2EnvironmentWithOptions(None, &folder, None, &handler) }
                .map_err(webview2_com::Error::WindowsError)
        }),
        Box::new(move |result, environment| {
            let _ = tx.send(result.and_then(|()| environment.ok_or_else(|| E_POINTER.into())));
            Ok(())
        }),
    )
    .map_err(|e| match e {
        webview2_com::Error::WindowsError(w) if w.code().0 == RUNTIME_MISSING => WebLoginError(
            "the Microsoft Edge WebView2 Runtime is not installed (get it from https://go.microsoft.com/fwlink/p/?LinkId=2124703)"
                .into(),
        ),
        e => fail("cannot start WebView2", e),
    })?;
    rx.recv().map_err(|e| fail("cannot start WebView2", e))?.map_err(|e| fail("cannot start WebView2", e))
}

/// An InPrivate controller where the runtime supports it (`ICoreWebView2Environment10`), a normal one otherwise
/// (the profile directory is thrown away either way).
fn create_controller(env: &ICoreWebView2Environment, hwnd: HWND) -> Result<ICoreWebView2Controller, WebLoginError> {
    let (tx, rx) = mpsc::channel();
    let env = env.clone();
    CreateCoreWebView2ControllerCompletedHandler::wait_for_async_operation(
        Box::new(move |handler| {
            // SAFETY: `hwnd` is our live window; options and handler are valid COM objects.
            unsafe {
                if let Ok(env10) = env.cast::<ICoreWebView2Environment10>() {
                    if let Ok(options) = env10.CreateCoreWebView2ControllerOptions() {
                        let _ = options.SetIsInPrivateModeEnabled(true);
                        return env10
                            .CreateCoreWebView2ControllerWithOptions(hwnd, &options, &handler)
                            .map_err(webview2_com::Error::WindowsError);
                    }
                }
                env.CreateCoreWebView2Controller(hwnd, &handler).map_err(webview2_com::Error::WindowsError)
            }
        }),
        Box::new(move |result, controller| {
            let _ = tx.send(result.and_then(|()| controller.ok_or_else(|| E_POINTER.into())));
            Ok(())
        }),
    )
    .map_err(|e| fail("cannot create the WebView2 control", e))?;
    rx.recv().map_err(|e| fail("cannot create the WebView2 control", e))?.map_err(|e| fail("cannot create the WebView2 control", e))
}

fn take_pwstr(p: PWSTR) -> String {
    CoTaskMemPWSTR::from(p).to_string()
}

/// Everything an `IStream` holds, as UTF-8 (lossy).
fn read_stream(stream: &IStream) -> String {
    let mut out = Vec::new();
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let mut read = 0u32;
        // SAFETY: `buf` is writable for its whole length; `read` receives how much was written.
        let hr = unsafe { stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut read)) };
        if hr.is_err() || read == 0 {
            break;
        }
        out.extend_from_slice(&buf[..read as usize]);
        if out.len() > crate::MAX_FRAME_LEN {
            break; // Not a sign-in answer (those are ~4 KB).
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

type Captured = Rc<RefCell<Option<WebLoginCapture>>>;

/// Keep the first sign-in seen and close the window.
fn found(captured: &Captured, hwnd: HWND, capture: WebLoginCapture, source: &str) {
    if captured.borrow().is_some() {
        return;
    }
    tracing::info!(
        source,
        ticket = capture.ticket.is_some(),
        remember_me_ticket = capture.remember_me_ticket.is_some(),
        "web login: signed in; closing the window"
    );
    *captured.borrow_mut() = Some(capture);
    // SAFETY: posting to our own window; it closes once the current callback returns.
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// Watch every response for the page's sign-in answer.
fn watch_responses(webview: &ICoreWebView2, hwnd: HWND, captured: Captured) -> windows::core::Result<()> {
    let webview2: ICoreWebView2_2 = webview.cast()?;
    let handler = WebResourceResponseReceivedEventHandler::create(Box::new(move |_sender, args| {
        let Some(args) = args else { return Ok(()) };
        if captured.borrow().is_some() {
            return Ok(());
        }
        // SAFETY: plain COM getters on objects WebView2 handed us; strings are CoTaskMem-owned and freed by the wrapper.
        unsafe {
            let request = args.Request()?;
            let response = args.Response()?;
            let (mut uri, mut method, mut status) = (PWSTR::null(), PWSTR::null(), 0i32);
            request.Uri(&mut uri)?;
            request.Method(&mut method)?;
            response.StatusCode(&mut status)?;
            let (uri, method) = (take_pwstr(uri), take_pwstr(method));
            if !weblogin::is_session_response(&uri, &method, status) {
                return Ok(());
            }
            let captured = captured.clone();
            response.GetContent(&WebResourceResponseViewGetContentCompletedHandler::create(Box::new(move |result, stream| {
                match (result, stream) {
                    (Ok(()), Some(stream)) => match weblogin::capture_from_session_json(&read_stream(&stream)) {
                        Some(c) => found(&captured, hwnd, c, "session response"),
                        // A 2FA challenge: the page asks for the code and posts again.
                        None => tracing::info!("web login: session answer without a sign-in yet (2FA?)"),
                    },
                    (r, _) => tracing::warn!(error = ?r.err(), "web login: cannot read a session answer"),
                }
                Ok(())
            })))?;
        }
        Ok(())
    }));
    let mut token = 0i64;
    // SAFETY: registering a handler on a live webview.
    unsafe { webview2.add_WebResourceResponseReceived(&handler, &mut token) }
}

/// Fallback: once on `/ready`, read the web app's stored login data.
fn watch_navigation(webview: &ICoreWebView2, hwnd: HWND, captured: Captured) -> windows::core::Result<()> {
    let wv = webview.clone();
    let handler = NavigationCompletedEventHandler::create(Box::new(move |_sender, _args| {
        if captured.borrow().is_some() {
            return Ok(());
        }
        let mut source = PWSTR::null();
        // SAFETY: COM getter on our own webview.
        unsafe { wv.Source(&mut source)? };
        if !weblogin::is_login_finished_url(&take_pwstr(source)) {
            return Ok(());
        }
        tracing::info!("web login: reached the post-login page; reading the stored login data");
        let captured = captured.clone();
        let script = HSTRING::from(weblogin::LOGIN_DATA_SCRIPT);
        // SAFETY: running a script in our own webview with a valid completion handler.
        unsafe {
            wv.ExecuteScript(
                &script,
                &ExecuteScriptCompletedHandler::create(Box::new(move |result, json| {
                    match result.ok().and_then(|()| weblogin::capture_from_script_result(&json)) {
                        Some(c) => found(&captured, hwnd, c, "stored login data"),
                        None => tracing::warn!("web login: no stored login data on the post-login page"),
                    }
                    Ok(())
                })),
            )?;
        }
        Ok(())
    }));
    let mut token = 0i64;
    // SAFETY: registering a handler on a live webview.
    unsafe { webview.add_NavigationCompleted(&handler, &mut token) }
}

fn create_window() -> Result<HWND, WebLoginError> {
    // SAFETY: plain Win32 window creation with a static class name and our own window procedure.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|e| fail("no module handle", e))?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("DaisyUbisoftLogin"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&class); // Fails harmlessly if a previous login in this process registered it.
        let scale = GetDpiForSystem().max(96) as i32;
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("DaisyUbisoftLogin"),
            w!("Sign in to Ubisoft — Daisy"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            520 * scale / 96,
            780 * scale / 96,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| fail("cannot create the sign-in window", e))
    }
}

/// Show Ubisoft's login page at `url` until the person signs in (`Some`) or closes the window (`None`). Blocks the
/// calling thread, which becomes the window's (COM single-threaded) UI thread.
pub fn sign_in(url: &str) -> Result<Option<WebLoginCapture>, WebLoginError> {
    // SAFETY: initialises COM for this thread; balanced by CoUninitialize below.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    if hr.is_err() {
        return Err(fail("cannot initialise COM", hr.message()));
    }
    // SAFETY: process-wide DPI awareness, so the page isn't blurry; failure (already set) is harmless.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let profile = profile_dir();
    let result = run_window(url, &profile);
    CONTROLLER.with(|c| {
        if let Some(c) = c.borrow_mut().take() {
            // SAFETY: closing our controller; ends its browser processes.
            unsafe {
                let _ = c.Close();
            }
        }
    });
    remove_profile(&profile);
    // SAFETY: balances CoInitializeEx above.
    unsafe { CoUninitialize() };
    result
}

fn run_window(url: &str, profile: &Path) -> Result<Option<WebLoginCapture>, WebLoginError> {
    let hwnd = create_window()?;
    let env = create_environment(profile)?;
    let controller = create_controller(&env, hwnd)?;
    CONTROLLER.with(|c| *c.borrow_mut() = Some(controller.clone()));
    let captured: Captured = Rc::new(RefCell::new(None));
    // SAFETY: COM calls on the controller and webview we just created, on their UI thread.
    unsafe {
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        controller.SetBounds(r).map_err(|e| fail("WebView2", e))?;
        controller.SetIsVisible(true).map_err(|e| fail("WebView2", e))?;
        let webview = controller.CoreWebView2().map_err(|e| fail("WebView2", e))?;
        watch_responses(&webview, hwnd, captured.clone()).map_err(|e| fail("cannot watch the login page", e))?;
        watch_navigation(&webview, hwnd, captured.clone()).map_err(|e| fail("cannot watch the login page", e))?;
        webview.Navigate(&HSTRING::from(url)).map_err(|e| fail("cannot open the login page", e))?;
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);

        let mut msg = MSG::default();
        loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                -1 => return Err(fail("message loop", windows::core::Error::from_thread())),
                0 => break,
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
    let capture = captured.borrow_mut().take();
    Ok(capture)
}
