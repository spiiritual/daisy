# Daisy — Separated Daemon + GPUI Launcher & Overlay Plan

## Architectural Decisions
- **Project name & crates:** **Daisy** (`daisy-daemon`, `daisy-app`, `daisy-ipc`).
- **Process separation (Option A):**
  - `daisy-daemon` (`upc.exe` stand-in, renamed from `upc-lite`) remains a **headless, zero-GPU pipe daemon** (~5–10 MB RAM). If the UI crashes, hangs, or is restarted during development, the game's `uplay_ipc` connection stays alive and never disconnects.
  - `daisy-app` is a separate **GPUI** process that renders both the future launcher window and the in-game overlay, talking to `daisy-daemon` over a local named pipe (`\\.\pipe\terminal_<sid>_daisy_control`).
  - **Fail-safe cursor handoff:** If `daisy-app` crashes or disconnects while the overlay is open, `daisy-daemon` automatically broadcasts `OverlayStateChangedPush(Hidden)` to the game so the player's cursor is never trapped.
- **Auth scope:** Steam-first now; keep the existing `AuthProvider` trait in `daisy-daemon` so standalone Ubisoft login (email/password + 2FA) can plug in later without changing pipes or UI.
- **Anti-cheat boundary (unchanged):** Zero DLL injection, zero hooking of game processes. The overlay is an external transparent topmost Win32 window positioned over the game HWND.

## Workspace Layout
```
crates/
├── daisy-ipc/     # NEW: tiny serde-only crate for daemon ↔ app control pipe types & framing
├── daisy-daemon/  # RENAMED from upc-lite: headless daemon (pipes, auth, demux, avatars, control pipe)
├── daisy-app/     # NEW: GPUI app (overlay window first; later tray + main launcher window)
├── upcswap/       # EXISTING: swaps upc.exe ↔ daisy-daemon (keeps LITE_MARKER compatibility)
└── pipe-fixture/  # EXISTING: test fixture
```

---

## Phase 1: Overlay IPC + GPUI Overlay Spike (Start Here)

**Goal:** De-risk GPUI as a transparent topmost overlay over Rainbow Six Siege and prove end-to-end cursor handoff (`Shift+F2` and Siege's in-game "Open Overlay" button) before building out full launcher features.

### 1A. Protocol & Daemon (`upc-control` + `upc-lite`)
1. **Document overlay IPC** in `docs/protocol.md` from `captures/overlay.jsonl`:
   - `IpcReq.9`: `OverlayShowReq { 1: req_id, 2: section }`
   - `IpcRsp.6.1`: `OverlayShowRsp { 1: req_id, 2: result (1 = ok) }`
   - `IpcRsp.6.7`: `OverlayStateChangedPush { 1: state (2 = showing, 3 = hidden) }` broadcast to all open `uplay_ipc` connections.
   - *(Note: current `proto.rs` `OverlayReq`/`OverlayRsp` on tags 8/5 will be kept as-is or renamed cleanly so nothing breaks.)*
2. **Add `crates/upc-control`:**
   - Newline-delimited JSON messages over `\\.\pipe\terminal_<sid>_upc_lite_control`:
     - `DaemonEvent`: `Snapshot { session, active_game_pids, overlay_open }`, `OverlayShowRequested { section, game_pid }`, `SessionUpdated { profile_id, display_name, username }`, `GamePidsUpdated { pids }`.
     - `UiCommand`: `SetOverlayOpen { open: bool }`, `RequestSnapshot`.
   - No tickets or secrets sent over the control pipe.
3. **Wire overlay & control pipe in `upc-lite`:**
   - Track active `uplay_ipc` writers (and their game PIDs from `InitReq`) in `AppState` so `upc-lite` can broadcast `IpcRsp.6.7` (`OverlayStateChangedPush`) to every open `uplay_ipc` connection.
   - Handle `IpcReq.9` (`OverlayShowReq`): reply immediately with `IpcRsp.6.1` (`result = 1`) and emit `DaemonEvent::OverlayShowRequested` to connected `upc-ui` clients.
   - Handle `UiCommand::SetOverlayOpen { open }`: update `overlay_open` state and broadcast `6 { 7 { 1: 2 | 3 } }` to all open `uplay_ipc` connections.
   - On `upc-ui` disconnect: if `overlay_open` was `true`, automatically reset to `false` and broadcast `6 { 7 { 1: 3 } }`.
   - Add unit + integration tests for `OverlayShowReq` → `OverlayShowRsp`, broadcast to multiple `uplay_ipc` connections, and disconnect fail-safe.

### 1B. Minimal GPUI Overlay (`crates/upc-ui`)
1. **Control pipe client** with background auto-reconnect loop (so `upc-ui` can be started/restarted at any time while Siege is running).
2. **Global hotkey listener** (`Shift+F2` via Win32 `RegisterHotKey` on a dedicated message thread — no `WH_KEYBOARD_LL` hook).
3. **GPUI transparent topmost overlay window:**
   - `WindowBackgroundAppearance::Transparent`, borderless, no titlebar.
   - Win32 HWND setup (`WS_EX_TOPMOST | WS_EX_TOOLWINDOW`) and game-window rect tracking (find visible top-level HWND for `game_pid`, fall back to primary monitor).
   - **Show flow** (triggered by `Shift+F2` or `DaemonEvent::OverlayShowRequested`):
     - Align window to game bounds, show & focus GPUI window, send `UiCommand::SetOverlayOpen { open: true }`.
   - **Hide flow** (triggered by `Shift+F2`, `Esc`, or clicking outside/Close):
     - Hide GPUI window, send `UiCommand::SetOverlayOpen { open: false }`, restore focus to the game HWND.
   - **Spike UI:** translucent dark backdrop + centered GPUI card showing signed-in display name, active game PID, connection status to `upc-lite`, and a Close button.

### 1C. Phase 1 Verification (Live on Siege)
1. Launch Siege via Steam with `upc-lite` swapped in (`upcswap install`).
2. Start `upc-ui.exe` while Siege is at the main menu (verifies attach-while-running).
3. Click Siege's in-game **Open Overlay** button → GPUI overlay appears over Siege, mouse cursor is free to click inside GPUI.
4. Press `Esc` or `Shift+F2` → GPUI overlay hides, Siege recaptures cursor and logs/refreshes cleanly.
5. Press `Shift+F2` to open, then kill `upc-ui.exe` mid-overlay → verify `upc-lite` sends `Hidden`, Siege stays online and cursor is not stuck.

---

## Future Phases (Post-Spike Roadmap)
- **Phase 2 — Friends & Presence:** Sniff/implement `friends_service` on demux (or UbiServices social endpoints), expose friends + presence + avatars over `upc-control`, render friends list & invite toasts in `upc-ui`.
- **Phase 3 — Main Launcher Window & System Tray:** Add tray icon, main GPUI launcher window, owned/installed game library (from demux `ownership_service`), launch button, settings (hotkey, theme, `upcswap` status, logs), and optional auto-launch of `upc-ui` from `upc-lite`.
- **Phase 4 — Standalone Login:** Add email/password + 2FA `AuthProvider` to `upc-lite` alongside Steam auth.
