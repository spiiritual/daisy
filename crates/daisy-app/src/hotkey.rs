//! The global overlay hotkey (default `Shift+F2`) via `RegisterHotKey` on a dedicated message-loop thread (no
//! low-level keyboard hook). Settings → Overlay hotkey re-registers it with a [`HotkeySpec`].

use std::sync::mpsc;
use std::thread::JoinHandle;

use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
    VK_F1, VK_OEM_3,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_HOTKEY, WM_QUIT, WM_USER,
};

const HOTKEY_ID: i32 = 1;

/// The modifiers held with a hotkey key.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Mods {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    /// The Windows key.
    pub win: bool,
}

/// A hotkey chord: modifiers plus one key (`F1`..`F24`, `A`..`Z`, `0`..`9` or `` ` ``).
///
/// A global hotkey swallows its chord in every app, so anything other than a function key must be held with
/// Ctrl, Alt or Win: a bare `K` (or `Shift + K`) would hijack typing everywhere. `F1`..`F24` may be bare.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct HotkeySpec {
    pub mods: Mods,
    /// Display form: `F2`, `K`, `` ` ``.
    pub key: String,
}

/// Why a key press can't become the overlay hotkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyReject {
    /// Not a key we can register (a bare modifier, Escape, arrows, ...).
    Unsupported,
    /// A typing key (letter, digit, punctuation) without Ctrl, Alt or Win.
    NeedsModifier,
}

impl std::fmt::Display for HotkeyReject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            HotkeyReject::Unsupported => "that key can't be a global hotkey",
            HotkeyReject::NeedsModifier => "letters, digits and symbols need Ctrl, Alt or Win",
        })
    }
}

impl HotkeySpec {
    pub fn shift_f2() -> Self {
        HotkeySpec { mods: Mods { shift: true, ..Mods::default() }, key: "F2".into() }
    }

    /// Build from a key name as GPUI reports it (`f2`, `k`, `` ` ``), enforcing the modifier rule above.
    pub fn from_key(mods: Mods, key: &str) -> Result<Self, HotkeyReject> {
        let key = normalize_key(key).ok_or(HotkeyReject::Unsupported)?;
        let spec = HotkeySpec { mods, key };
        spec.validate()?;
        Ok(spec)
    }

    /// Check the chord is registrable and won't hijack typing.
    pub fn validate(&self) -> Result<(), HotkeyReject> {
        if vk_for(&self.key).is_none() {
            return Err(HotkeyReject::Unsupported);
        }
        if !is_function_key(&self.key) && !(self.mods.ctrl || self.mods.alt || self.mods.win) {
            return Err(HotkeyReject::NeedsModifier);
        }
        Ok(())
    }

    /// `Ctrl + Shift + F2`.
    pub fn label(&self) -> String {
        let mut parts: Vec<&str> = Vec::new();
        if self.mods.win {
            parts.push("Win");
        }
        if self.mods.ctrl {
            parts.push("Ctrl");
        }
        if self.mods.alt {
            parts.push("Alt");
        }
        if self.mods.shift {
            parts.push("Shift");
        }
        parts.push(&self.key);
        parts.join(" + ")
    }

    /// The Win32 virtual-key code for [`HotkeySpec::key`].
    pub fn vk(&self) -> Option<u32> {
        vk_for(&self.key)
    }

    fn modifiers(&self) -> HOT_KEY_MODIFIERS {
        let mut m = MOD_NOREPEAT;
        if self.mods.ctrl {
            m |= MOD_CONTROL;
        }
        if self.mods.alt {
            m |= MOD_ALT;
        }
        if self.mods.shift {
            m |= MOD_SHIFT;
        }
        if self.mods.win {
            m |= MOD_WIN;
        }
        m
    }
}

fn is_function_key(key: &str) -> bool {
    key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()).is_some_and(|n| (1..=24).contains(&n))
}

fn normalize_key(key: &str) -> Option<String> {
    let k = key.trim();
    if k == "`" {
        return Some("`".into());
    }
    if let Some(n) = k.strip_prefix(['f', 'F']).and_then(|n| n.parse::<u32>().ok()) {
        return (1..=24).contains(&n).then(|| format!("F{n}"));
    }
    let mut chars = k.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase().to_string()),
        _ => None,
    }
}

fn vk_for(key: &str) -> Option<u32> {
    if key == "`" {
        return Some(VK_OEM_3 as u32);
    }
    if let Some(n) = key.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        return (1..=24).contains(&n).then(|| VK_F1 as u32 + n - 1);
    }
    let mut chars = key.chars();
    match (chars.next(), chars.next()) {
        // 'A'..'Z' and '0'..'9' are their own VK codes.
        (Some(c), None) if c.is_ascii_uppercase() || c.is_ascii_digit() => Some(c as u32),
        _ => None,
    }
}

/// The registered hotkey. Dropping it unregisters the hotkey and stops the thread.
pub struct Hotkey {
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl Hotkey {
    /// Register `Shift+F2`; `on_press` runs on the hotkey thread for every press (auto-repeat suppressed).
    pub fn register_shift_f2(on_press: impl Fn() + Send + 'static) -> Result<Self, String> {
        Self::register(&HotkeySpec::shift_f2(), on_press)
    }

    /// Register `spec`; `on_press` runs on the hotkey thread for every press (auto-repeat suppressed).
    pub fn register(spec: &HotkeySpec, on_press: impl Fn() + Send + 'static) -> Result<Self, String> {
        let label = spec.label();
        spec.validate().map_err(|e| format!("{label}: {e}"))?;
        let vk = spec.vk().ok_or_else(|| format!("{label} cannot be registered as a global hotkey"))?;
        let mods = spec.modifiers();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let thread = std::thread::Builder::new()
            .name("daisy-hotkey".into())
            .spawn(move || unsafe {
                let mut msg: MSG = std::mem::zeroed();
                // Make sure this thread has a message queue before anyone PostThreadMessage()s to it.
                PeekMessageW(&mut msg, std::ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
                let tid = GetCurrentThreadId();
                if RegisterHotKey(std::ptr::null_mut(), HOTKEY_ID, mods, vk) == 0 {
                    let err = std::io::Error::last_os_error();
                    let _ = ready_tx.send(Err(format!("RegisterHotKey({label}) failed: {err}")));
                    return;
                }
                let _ = ready_tx.send(Ok(tid));
                // GetMessageW returns 0 on WM_QUIT and -1 on error.
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    if msg.message == WM_HOTKEY && msg.wParam == HOTKEY_ID as usize {
                        on_press();
                    }
                }
                UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
                tracing::debug!("hotkey thread exiting");
            })
            .map_err(|e| format!("spawn hotkey thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self { thread_id, thread: Some(thread) }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err("hotkey thread died before registering".into()),
        }
    }
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods { ctrl: false, alt: false, shift: false, win: false };
    const SHIFT: Mods = Mods { shift: true, ..NONE };
    const CTRL: Mods = Mods { ctrl: true, ..NONE };
    const ALT: Mods = Mods { alt: true, ..NONE };
    const WIN: Mods = Mods { win: true, ..NONE };

    #[test]
    fn labels_and_keys() {
        assert_eq!(HotkeySpec::shift_f2().label(), "Shift + F2");
        assert_eq!(HotkeySpec::shift_f2().validate(), Ok(()));
        let h = HotkeySpec::from_key(Mods { ctrl: true, alt: true, ..NONE }, "k").unwrap();
        assert_eq!(h.label(), "Ctrl + Alt + K");
        assert_eq!(h.vk(), Some('K' as u32));
        assert_eq!(HotkeySpec::from_key(NONE, "f12").unwrap().vk(), Some(VK_F1 as u32 + 11));
        assert_eq!(HotkeySpec::from_key(CTRL, "`").unwrap().vk(), Some(VK_OEM_3 as u32));
        assert_eq!(HotkeySpec::from_key(Mods { win: true, shift: true, ..NONE }, "7").unwrap().label(), "Win + Shift + 7");
        for bad in ["escape", "shift", "left", "f25", "f0", "", "ab"] {
            assert_eq!(HotkeySpec::from_key(CTRL, bad), Err(HotkeyReject::Unsupported), "{bad}");
        }
    }

    #[test]
    fn typing_keys_need_ctrl_alt_or_win() {
        // Bare or Shift-only letters, digits and punctuation would hijack typing in every app.
        for key in ["k", "a", "7", "0", "`"] {
            for mods in [NONE, SHIFT] {
                assert_eq!(HotkeySpec::from_key(mods, key), Err(HotkeyReject::NeedsModifier), "{mods:?} {key}");
            }
            for mods in [CTRL, ALT, WIN, Mods { ctrl: true, shift: true, ..NONE }] {
                assert!(HotkeySpec::from_key(mods, key).is_ok(), "{mods:?} {key}");
            }
        }
        // A hand-built spec is checked too (Hotkey::register validates before RegisterHotKey).
        let bare = HotkeySpec { mods: NONE, key: "K".into() };
        assert_eq!(bare.validate(), Err(HotkeyReject::NeedsModifier));
        assert!(Hotkey::register(&bare, || {}).is_err());
    }

    #[test]
    fn function_keys_are_allowed_bare_or_with_modifiers() {
        for key in ["f1", "F2", "f12", "f24"] {
            for mods in [NONE, SHIFT, CTRL, ALT, WIN] {
                assert!(HotkeySpec::from_key(mods, key).is_ok(), "{mods:?} {key}");
            }
        }
    }
}
