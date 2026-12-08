# Daisy — Design

## Vision
Eliminate Ubisoft Connect completely. **Steam is the only launcher UI; Daisy is the invisible bridge underneath.**

- **For Steam-bought Ubisoft games** (e.g. Rainbow Six Siege): click Play in Steam → game launches in under a second with zero Ubisoft Connect installed, zero background bloat, and automatic Steam-linked account switching.
- **For non-Steam Ubisoft games** (e.g. UNO): browse, install, uninstall, reinstall, and play them directly inside Steam—powered by a headless `daisy-daemon` backend and an optional Millennium Steam plugin that bundles Daisy.
- **Multi-account first:** store multiple Ubisoft accounts cleanly; switch accounts per game or follow the active Steam account with no logout/2FA dance.
- **No standalone launcher window:** `daisy-app` (GPUI) is strictly the **in-game overlay** (friends, invites, `Shift+F2`), never a desktop game launcher.

## Core Architecture

```text
[ Steam UI (React / CEF) ]  <── Optional Millennium plugin (Library, Install/Uninstall,
         │                       Progress, Account switcher — bundles Daisy)
         ▼
[ Plugin Backend ]          <── Thin Lua/Python RPC glue inside Millennium
         │
         ▼
[ daisy-daemon (Rust) ]     <── Headless, zero-GPU core (also usable standalone via CLI)
   ├── Pipe server          (upc_r2_loader64.dll / uplay_r264.dll named pipes & protobufs)
   ├── Auth & accounts      (Steam ticket auth + direct UbiServices email/2FA + multi-account store)
   ├── Demux (dmx) client   (ownership tokens, game tickets, friends/presence, invites, downloads)
   ├── Game manager         (dmx manifest/chunk downloader, delta updater, uninstaller)
   ├── Steam sync           (shortcuts.vdf + grid/hero/logo artwork)
   └── Control pipe         (daisy-ipc: \\.\pipe\terminal_<sid>_daisy_control)
         │
         ▼
[ daisy-app (GPUI) ]        <── In-game overlay ONLY (spawned/shown only while playing:
                                 transparent topmost Win32 window over game HWND,
                                 Shift+F2, friends list, UNO friend-picker & invite toasts)
```

When you aren't installing or playing a Ubisoft game, **nothing runs in the background.**

## How the Overlay Works (`daisy-app` + `daisy-ipc`)
We keep the exact same out-of-process GPUI overlay architecture already proven on Siege (`zeron/invite-friend-interactions-test`):
- `daisy-app` runs as a separate **GPUI** process rendering a transparent, borderless, topmost Win32 window aligned to the game's HWND (`WS_EX_TOPMOST | WS_EX_TOOLWINDOW`), talking to `daisy-daemon` over `daisy-ipc`.
- **Zero DLL injection / zero graphics hooks** into game processes.
- **Fail-safe cursor handoff:** If `daisy-app` crashes or disconnects while open, `daisy-daemon` automatically broadcasts `OverlayStateChangedPush(Hidden)` so the player's cursor is never trapped.
- **Works identically for Siege and UNO:**
  - Siege: `Shift+F2` or in-game "Open Overlay" → `OverlayShowReq` → `daisy-app` shows over the game.
  - UNO (`upc_r2_loader64.dll`): `UPC_OverlayFriendSelectionShow` / `UPC_OverlayFriendInvitationShow` → `daisy-daemon` notifies `daisy-app` over `daisy-ipc` to show the friend picker, then returns the selection to UNO over the named pipe. Incoming `dmx` invites surface as GPUI overlay toasts (Accept / Decline) and send `UPC_Event_MultiplayerInviteAccepted` back to UNO.
- **Independent of Steam/Millennium:** Because the overlay lives in `daisy-app` rather than inside Steam's CEF overlay, it works the same whether launched via Millennium or standalone CLI, and Steam updates can't break in-game invites.

## Goals / Non-goals / Anti-goals
- **Goals:**
  - Headless, low-memory Rust core (`daisy-daemon`) with near-instant game startup.
  - Zero Ubisoft Connect installation required (registry stub + `upc.exe` shim for Steam games; `dmx` downloader for non-Steam games).
  - Multi-account support (per-account tokens in Windows Credential Manager, per-`user_id` save/cache isolation).
  - Native-feeling Steam integration via a Millennium plugin bundling Daisy, plus standalone CLI support.
  - Fast, out-of-process GPUI in-game overlay (`daisy-app`) for friends, invites, and overlay-driven games like UNO.
- **Non-goals:**
  - A standalone desktop launcher window in `daisy-app` (no library grid, store, news feed, or Play button outside Steam).
  - Reimplementing Ubisoft's store, achievements browser, or Chromium webviews.
- **Anti-goals (failure even if it "works"):**
  - **Anything loaded into or injected into game processes** (no replacing `uplay_r264.dll`/`upc_r2_loader64.dll`, no custom DX/Vulkan overlay hook — anti-cheat safety for BattlEye/EAC/Sentinel).
  - Modifying game files.
  - Irreversible system changes (any swap/registry stub must be cleanly restorable).
  - Testing unverified protocol changes on a main account before proving them safe on a throwaway account.

## What Carries Over
- **From `main`:** `pipes.rs`, `framing.rs`, `proto.rs`, `handler.rs`, `auth.rs`, `dmx.rs`, `avatars.rs`, and `lifecycle.rs` (`upcswap` and `tools/sniffer` have since been removed).
- **From `zeron/invite-friend-interactions-test` (`cd675fa`):** The `daisy-daemon` / `daisy-ipc` / `daisy-app` split, the GPUI transparent topmost overlay, `OverlayShowReq` / `OverlayStateChangedPush` handling, and fail-safe cursor handoff. Only the "future main launcher window" scope from that plan is dropped.

## Milestones
1. **Merge & Consolidate Core (`daisy-daemon` + `daisy-ipc` + `daisy-app`):**
   - Bring the `daisy-*` split and GPUI overlay from `zeron/invite-friend-interactions-test` cleanly into `main`.
   - Finish Siege online + in-game friends + GPUI overlay verification.
   - Support Zero-Connect mode for Steam games (minimal registry stub + `upc.exe` shim, no Ubisoft Connect install required).
   - Remove Siege-specific hardcoding (`product_id`, app IDs, launch paths).
2. **Multi-Account Auth & Non-Steam Launching (UNO):**
   - Direct Ubisoft login (email/password/2FA + `rememberMe` refresh) with multi-account storage.
   - Launch installed non-Steam games (`daisy run <product_id> [--account <id>]`) + `shortcuts.vdf` / grid art sync.
   - Wire UNO's friend-picker & invite flows (`UPC_OverlayFriendSelectionShow` / `MultiplayerInvite*`) through `daisy-ipc` into `daisy-app`.
3. **Headless Game Manager (`dmx` downloader):**
   - Query owned Ubisoft library across accounts.
   - Download, delta-update, verify, and uninstall games via `dmx` manifests/CDN.
4. **Millennium Steam Plugin:**
   - Bundle `daisy-daemon` + `daisy-app` inside a Millennium plugin.
   - Surface uninstalled/installed Ubisoft games inside Steam's UI with Install / Uninstall / Account-picker / Progress controls.
