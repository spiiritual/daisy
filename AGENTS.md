# AGENTS.md — Engineering Rules for Daisy

Daisy eliminates Ubisoft Connect: **Steam** (via a Millennium 3.x plugin) is the only launcher UI, **`daisy-daemon`** (Rust) is the headless bridge/downloader underneath, and **`daisy-app`** (GPUI) is strictly the out-of-process in-game overlay.

---

## 1. Non-Negotiable Engineering Rules

1. **No fake UI, no placeholders, and never "fix" an unwired feature by hiding it.**
   - Never ship UI controls that pretend to work locally without a real backend (e.g., local-only "sent" chat messages, dead toggles, zeroed placeholder tabs).
   - If a feature is missing its backend, **build the real feature end-to-end**. Never hide, stub, or remove a feature to pass QA unless the user explicitly approves cutting or deferring it.
2. **Empirical testing over mocks.**
   - Unit tests and mocks are necessary, never sufficient. Always verify integration boundaries empirically against the real runtime:
     - Real Steam + Millennium 3.6.3 CEF/Lua bridge (e.g. via CDP on `http://127.0.0.1:8080` and live `webhelper_js.txt`),
     - Real release `daisy-daemon.exe` and `daisy-app.exe` windows/processes,
     - Real `irm | iex` in Windows PowerShell 5.1 against the actual packaged zip,
     - Real game launches when testing launch/IPC/savegame changes.
   - Never declare a feature "working" if it was only exercised through a mocked harness.
3. **Architecture & anti-goals.**
   - **Never** inject Daisy's own DLLs or code into games, replace signed Ubisoft DLLs (`uplay_r264.dll`, `uplay_aux_r164.dll`, `overlay64.dll`), or modify game files. Letting Ubisoft's own signed `UbisoftGameLauncher.exe` load Ubisoft's own signed `overlay64.dll` via `OverlayInjectionMethod::Default` (matching real Ubisoft Connect) is allowed.
   - Everything touching the OS or registry must be **100% reversible**.
   - Keep user-facing copy free of internal jargon (say **Replace Ubisoft Connect**, never "Zero-Connect").
4. **Confirm design & product tradeoffs with the user first.**
   - Surface architectural, UX, and scope decisions before implementing.

---

## 2. Hard-Won Platform Gotchas (Do Not Re-Learn These)

### Millennium 3.6.3 (Steam Plugin)
- **JS → Lua argument marshalling:** `Millennium.callServerMethod(plugin, method, { b: 1, a: 2 })` does **not** pass a Lua table. It unpacks values as **separate positional Lua arguments in alphabetical key order** (`(2, 1)`), drops `undefined` (shifting later args), and preserves `null`.
  - Every exported Lua function taking arguments **must** unpack via `call_args(sorted_names, ...)` in `plugins/millennium/backend/main.lua`.
  - `frontend/index.js` `backend()` converts `undefined` to `null` before calling `Millennium.callServerMethod`.
  - Keep the static contract test in `plugins/millennium/tests/test_backend.py` enforcing every `backend('X', {...})` call against `main.lua`.
- **Process model:** Millennium runs each plugin's Lua VM in its own `millennium.luavm64.exe` child of `steam.exe`, **not** inside `steam.exe`. Resolve Steam's PID via `win32.ancestor("steam")` (`NtQueryInformationProcess`, ~0.17 ms), never `GetCurrentProcessId()`.
- **No polling timers:** Keep plugin lifecycle (dormant listener, settings, accounts) strictly event-driven.

### `daisy-daemon` (Rust Headless Bridge & Downloader)
- **Dormant listener (`daisy-daemon listen`) 90-day uptime invariants:**
  - When no Ubisoft game is running, the listener must be **100% inert**: zero hotkeys, zero `daisy-app.exe`, zero network connections, zero disk I/O, zero CPU polling (pure IOCP pipe waits + OS `WaitForSingleObject` on `--watch-pid`).
  - Every game session lives in a self-contained scope that tears down completely on exit with verified **zero** Tokio task, memory, or Win32 handle leaks.
  - Only run when **Replace Ubisoft Connect** is ON and at least one Ubisoft account is signed in; never kill an active match on plain `listen --stop`.
- **Ubisoft `dmx` single-connection limit:** `dmx.upc.ubisoft.com` allows only **one** live connection per account. Always delay `friends_service` until after the game's `InitReq` so it never kicks Denuvo or game-ticket auth.
- **Denuvo token cache key:** Games put a fresh random nonce into `request_token` every launch. Cache activations by `(profile_id, product_id, secure_dlc)` and honor `InvalidateCachedTokenReq`.
- **Savegames:** Always prefer an existing Ubisoft Connect `savegames\` folder (`InstallDir`, machine/user backup, or `%ProgramFiles(x86)%\Ubisoft\Ubisoft Game Launcher\`) before falling back to `%LOCALAPPDATA%\daisy\savegames\`. Never split an existing player's saves.
- **Windows `upc.exe` name penalty:** Windows adds ~1.0 s startup latency to any binary named `upc.exe`. Prefer running as `daisy-daemon.exe` (via `listen` or `run`) so games connect straight to open pipes and skip `UbisoftGameLauncher.exe` + `upc.exe`.
- **GUI subsystem stdout:** Release `daisy-daemon.exe` is a GUI-subsystem binary so it never flashes a console window; callers must redirect stdout/stderr when reading CLI output.

### `daisy-app` (GPUI In-Game Overlay)
- **Window & input safety:**
  - When closed, the window must be hidden or click-through (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`) and never steal focus.
  - When open, losing focus (Alt+Tab, Win+D, opening a link, clicking another app) must **immediately dismiss** the overlay without yanking focus back to the game.
  - Only register the global hotkey while `active_game_pids` is non-empty; unregister it as soon as the last game exits.
  - Bare single keys are never allowed as global hotkeys (require Ctrl/Alt/Win for non-F-keys).

### Security & Distribution
- Self-updater (`plugins/millennium/backend/updater.ps1`) and public installer (`install.ps1`) are hardcoded to `spiiritual/daisy` (plus `SteamClientHomebrew/Millennium` for `install.ps1`'s create-only Millennium install) with strict HTTPS + GitHub host allow-lists, SHA256 verification, zip-slip/device-name guards, and atomic/recoverable `.old` swaps (never delete `.old` if its primary file is missing).
- Runtime binaries live in admin-only `C:\Program Files\Daisy\runtime\` (never point `HKLM\...\InstallDir` at a user-writable folder).
- `install.ps1 -Uninstall` must refuse while Replace Ubisoft Connect is ON or its status is unknown (unless `-Force`).

---

## 3. Verification Commands

```powershell
# Rust workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# Millennium plugin + public installer
node plugins/millennium/build.mjs
python plugins/millennium/tests/test_backend.py

# Release package (outputs plugins/millennium/dist/daisy-v<ver>.zip + .sha256)
.\plugins\millennium\package.ps1
```
