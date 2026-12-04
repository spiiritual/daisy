# upc-lite — prototype design (2026-12-03)

## Intent
Replace Ubisoft Connect's `upc.exe` with a small, windowless program for **Rainbow Six Siege launched from Steam**.
Why: the real launcher is slow to start and heavy (~520 MB across `upc.exe` + 8 `UplayWebCore` browser processes).
Slimming the real launcher has already been tried and doesn't work.

## Success (prototype)
Steam → Play → Siege reaches the main menu **online**, with:
- the replacement using a small fraction of the real launcher's memory and starting noticeably faster.
- Friends list in-game working (stretch goal for the prototype; required before it's "done").

## Goals / non-goals / anti-goals
- **Goals:** sign in with the Steam account, hand Siege what it asks for over the pipes, friends.
- **Non-goals (prototype):** overlay, store, cloud saves, achievements sync, installs/updates, UI, other games, standalone (non-Steam) launching.
- **Anti-goals (failure even if it "works"):**
  - Anything loaded into or attached to Siege's processes (anti-cheat: BattlEye, EAC, Sentinel). Approach B was rejected for this reason.
  - Modifying Siege's game files.
  - A swap that can't be undone in one step. The real launcher must always be restorable.
  - Testing on the main account before the swap has proven safe on a throwaway account.

## Approaches considered
- **A — replace only `upc.exe` (chosen, as prototype).** Ubisoft's own `UbisoftGameLauncher.exe` and `uplay_r264.dll` stay untouched; ours answers on the same named pipes. Nothing new enters the game process.
- B — replace `uplay_r264.dll`. Rejected: loads inside Siege, in front of BattlEye.
- C — also replace `UbisoftGameLauncher.exe`. Rejected: tiny, exits early, no gain for extra work.

## What we know (from recon, `C:\Users\andrew\upc-lite-recon\session.log`)
- Chain: `RainbowSix.exe` → `UbisoftGameLauncher.exe` (base64 exe path/args) → `upc.exe -upc_uplay_id 1843 -uplay_steam_mode -upc_game_starter`.
- `upc.exe` creates 10 pipes named `\\.\pipe\terminal_1_<name>`; `game_start_ipc_pipe_` serves `UbisoftGameLauncher`, game processes connect with "API version 2.9.0" (likely `upc_api_process_ipc_pipe_standard` / `uplay_api_process_ipc_pipe_` — to confirm).
- Messages are protobuf (`mg::protocol::uplaydll` names visible in `uplay_r264.dll`).
- The game library looks up the pipe server's process and reads its file path, so the replacement must live at the real `upc.exe` path.
- Sign-in: Steam web-auth ticket → `public-ubiservices.ubi.com` ("Login Type: ticket, platform: Steam"). The real launcher uses its bundled `steam_api64.dll` for the Steam ticket.
- After start-up, Siege talks to Ubisoft's servers itself.

## Plan of work
1. **Pipe sniffer.** Record the messages on the pipes during a real launch by hooking pipe reads/writes **in `upc.exe` only** (never Siege). Decode them against the message names from `uplay_r264.dll`. Run it on a throwaway account.
2. **Swap tool.** One command to switch: rename `upc.exe` ↔ `upc.real.exe` and drop ours in; one command to restore.
3. **Prototype server.** Create the pipes Siege uses, run the start-up handshake for `UbisoftGameLauncher`, and answer the game's requests.
4. **Steam sign-in.** Steam ticket via `steam_api64.dll` → UbiServices session → user ID, name and ticket for the game.
5. **Friends.** Use whatever source step 1 shows the game relies on (UbiServices REST vs. the `dmx` connection).

## Calls made (correct any)
- **Language: Rust.** Small single exe, low memory, good named-pipe, async and protobuf support.
- **Project location:** `C:\Users\andrew\upc-lite\`.
- **The `dmx.upc.ubisoft.com` connection is deferred:** the prototype tries UbiServices-only first. Only if the sniffer shows Siege needs something only `dmx` provides (e.g. an ownership token) do we take that on.
- **Unanswered requests:** any request Siege sends that we don't handle gets a logged, harmless default reply rather than a crash, so the logs tell us what to implement next.

## Left to the builder
Exact pipe framing, message field layouts, and which of the 10 pipes are actually needed — all come out of step 1.
