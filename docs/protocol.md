# upc.exe ↔ Siege pipe protocol — notes from capture `siege-1` (2026-12-03)

Source: Frida sniffer on `upc.exe` (launcher build 13423), Siege launched from Steam, main menu + friends list, quit.
Raw capture is local-only (`captures/`, git-ignored) — it contains the account's email, UbiServices ticket and CD keys.
Field numbers below are from schema-less decoding; message names are **likely** matches, not confirmed.

## Framing
Every pipe, both directions: `u32 big-endian length` + one protobuf message. No other header.
Top-level messages are wrappers with one populated field (a oneof): requests are `Req`, replies `Rsp`, both keyed by field number.
Requests carry a request id at `<sub>.1.1` (e.g. 65536, 65537, …); the reply echoes it.

## Pipes used
All named `\\.\pipe\terminal_<session>_<name>` (session 1 here; derive from the user's session, don't hardcode).

| Pipe | Client | Needed by daisy-daemon? |
|---|---|---|
| `game_start_ipc_pipe_` | `UbisoftGameLauncher.exe` | **Yes** — start handshake |
| `uplay_api_process_ipc_pipe_` | each Siege stage (3 connections) | **Yes** — process registration |
| `uplay_ipc_pipe_` | each Siege stage (3 connections) | **Yes** — the game API |
| `uplay_overlay_ipc_pipe_` | `overlay64.dll` (Ubisoft's in-game overlay renderer, loaded by the game's `uplay_r2*.dll`) | For drawing `daisy-app` inside the game (exclusive fullscreen too): see [In-game surface](#in-game-surface-uplay_overlay_ipc_pipe_). `listen` binds it only during a game session. `setup` puts `overlay64.dll` / `overlay.dll` in the runtime |
| `uplay_aux_ipc_pipe_` | `uplay_aux_r1(64).dll` in Denuvo games (UNO `3352`) | **Yes** for those games — see [Denuvo](#denuvo-uplay_aux_ipc_pipe_) |
| `uplay_service_ipc_pipe_` | `UplayService.exe` (updater) | No |
| `upc_api_process_ipc_pipe_standard`, `orbit_…`, `uplay_protocol_…`, `crash_reporter_…` | none seen | Create them anyway in case of probes? (open question) |
| `mojo.*` | Chromium internals | No |
| `daisy_control` | `daisy-app` (ours) | Ours — the Daisy control pipe, see [Daisy control pipe](#daisy-control-pipe) |

daisy-daemon is upc-lite renamed. Its settings are `DAISY_*` environment variables; the old `UPC_LITE_*` names are still
read when the `DAISY_*` one is unset.

## Handshake (`game_start` pipe)
1. **In** (≈1 KB), `1.1`: launcher build (`13423`), product id (`1843`), `4: 1`, game exe path, game args (`-uplay_steam_mode`), a 64-bit value, `17: 2`, and **`22` = Steam block**:
   SteamID (as string, twice), app id `359550`, an auth-ticket-like blob (`22.2`: ids + 128-byte hex), `22.7` = id + 128-char base64 ticket, `22.9` = 480-char hex Steam session ticket, `22.12` = hex-encoded game dir.
   → **upc gets the Steam tickets handed to it.** daisy-daemon doesn't need to call `steam_api64.dll` itself.
2. **Out**, three frames: two progress frames `1.5.1.1 {1: step, 2: code, …}` (`{3,123}`, then `{1,113, 4:1}`), then the result `2.1 {1: 1, 2: 0, 8: 3, 9: [both steps]}`.
3. The launcher then restarts the game itself.

## Process registration (`uplay_api_process` pipe)
- **In** `2 {1: product 1843, 2: game pid, 3: 33556736 (API version 2.9.0 packed?), 5: 1}`
- **Out** `13 {1: 1, 3: 1, 4: 3, 6: 0}`

### Start-up stages and timing (recon launch, real launcher's log)
1. `RainbowSix.exe` connects to `uplay_api_process` and `uplay_ipc` (~1–2 s), then disconnects.
2. `RainbowSixLauncher.exe` connects to **`uplay_api_process` only** (~1 s), then disconnects.
3. **Nothing is connected for ~24 s** (`uplay_ipc` stays closed for ~27 s), then the real game connects to both pipes and
   stays until quit.
daisy-daemon treats any open `uplay_api_process` or `uplay_ipc` connection as "game present" and exits only after 60 s with none.

## Game API (`uplay_ipc` pipe) — per connection, in order
| # | Request (field) | Reply (field) | Likely names | Notes |
|---|---|---|---|---|
| 1 | `1` init: product, pid, api ver, nine `1` flags (subsystems) | `1` (≈2 KB) | InitReq / InitRsp | **See below — the important one** |
| 2 | `23 {1 {1: reqid}}` (×3 / ×2) | `15` (≈670 B) | ProductReq / ProductRsp (`GetProductListReq`) | List of owned products/DLC: `{1: product id, 2: 2, 3: 1, 4: 3, 6: 1}` each |
| 3 | `10 {1 {1: reqid, 2: profile id, 3: 2}}` (×13) | `7` (≈65.5 KB each) | AvatarReq / AvatarRsp | Avatars for 13 profiles (the friends list). 65.5 KB ≈ 128×128 RGBA raw |
| 4 | `8 {3 {1: reqid, 2: 6}}` | `5 {3 {1: reqid, 2: 1}}` | unknown (once guessed OverlayReq/Rsp) | Unknown; small. Not the overlay: see [Overlay](#overlay-uplay_ipc) |
| 5 | `20 {1 {1: reqid}}` | `14 {1 {…}}` (≈14 KB) | StoreReq / StoreRsp (`GetStoreProductsReq`) | In-game store catalogue (R6 Credits packs, prices, image URLs) |
| – | — | `14 {2: empty}` | Store push? | Unprompted, empty |
| – | `9 {1 {1: reqid, 2: section}}` | `6 {1 {1: reqid, 2: 1}}` | OverlayShowReq / OverlayShowRsp | Only when the player opens the overlay (`captures/overlay.jsonl`) |
| – | — | `6 {7 {1: state}}` | OverlayStateChangedPush | Unprompted, to every open connection |

### InitRsp (`1`) contents
- `1: 1` (result ok)
- `2` account (`mg.protocol.uplaydll.Account`): `1` `accountId` (profile id), `2` `username`, `3` `nameOnPlatform` (display name), `4` **email**, `5` `password`, `6` `country`
- `3: 1`, `4: 1843`
- `5`: repeated owned product ids (≈27)
- `6`: repeated `{product id, CD key}` (keys for DLC products; empty for 1843)
- `7: 0`
- `8`: **UbiServices ticket** (≈684 chars, JWE-style, `{"enc":"A128CBC","environment":"prod",…}`) — what the game uses to talk to Ubisoft directly
- `9`: repeated `{id, 0}` (≈12 entries, ids 2241…; unknown — achievements? subscriptions?)

## Exact layouts (re-checked against `siege-1` for daisy-daemon)
Encoding is proto2-style: the launcher writes zero-valued fields explicitly (e.g. step `{3: 0, 4: 0, 5: 0}`, `InitRsp.7: 0`),
and repeated scalars are **unpacked** (`InitRsp.5` is one tag per product id). `crates/daisy-daemon/src/proto.rs` reproduces the
captured bytes exactly for every reply below.

- **game_start in** `1 {1 {…}}`: `1` build (varint), `2` product, `4: 1`, `10` exe (string), `11` args (string), `12` u64, `17: 2`,
  `22` Steam block, `23` empty bytes. Steam block: `1` SteamID (string), `2 {1: 2, 2: int, 3: 0, 4: 84, 5: 128 raw bytes}`,
  `3` SteamID again, `4` app id (`359550`), `7 {1: int, 2: 128-char base64 string}`, `9` hex string (480 chars ⇒ a 240-byte
  Steam auth session ticket), `11: 1`, `12` game dir (raw bytes), `13: 0`.
- **game_start out**: progress is four levels deep — `1 {5 {1 {1 {step}}}}` (18 bytes); result `2 {1 {1: 1, 2: 0, 8: 3, 9 {1 {step}, 1 {step}}}}`
  (36 bytes), steps listed in the order `{1,113}`, `{3,123}`. A step is `{1, 2, 3, 4, 5}` all always written.
- **ProductRsp** `15 {1 {1: req_id, 2: 1, 3: [entries]}}`. The base game's entry is `{1: 1843, 2: 1, 3: 1, 4: 3, 6: 1}` (`2: 1`, not `2: 2`
  like DLC); some entries also carry `5: 0`, and some omit `3`/`4`. The real list has 45 entries.
- **`5` reply to `8`** `5 {3 {1: req_id, 2: 1}}` (`OverlayRsp` in `proto.rs`, a name kept from an early guess).
- **OverlayShowRsp** `6 {1 {1: req_id, 2: 1}}` and **OverlayStateChangedPush** `6 {7 {1: state}}`: see [Overlay](#overlay-uplay_ipc).
- **StoreRsp** `14 {1 {1: req_id, 2: 1, 3: [catalogue]}}`; the unprompted push is `14 {2: {}}`.
- **AvatarRsp** `7 {1 {1: req_id, 2: raw pixels, 3: 1}}` — no width/height fields. Pixels are **BGRA**, straight
  (not premultiplied) alpha, rows top to bottom, side² × 4 bytes. Confirmed by matching captured responses against the
  CDN image (mean abs error ≈ 2/255 as BGRA vs ≈ 34 as RGBA; a translucent avatar matched straight alpha, not
  premultiplied). See [Avatars](#avatars).
- **InitRsp.6** CD-key entries always write `2`, even empty (the base game's entry is `{1: 1843, 2: ""}`).
- **InitRsp.2** account strings (confirmed from `proto_uplaydll/UplayDll.proto` embedded in `uplay_r264.dll`): `1` `accountId` (UUID), `2` `username`, `3` `nameOnPlatform` (display name), `4` `email`, `5` `password`, `6` two-letter `country`.
- Request ids are `n << 16` for the first request of a kind and then count up (`65536, 65537, …`).

## UbiServices Steam sign-in (for daisy-daemon)
Source: the real `upc.exe` captured with a (since removed) Frida HTTP sniffer hooking Schannel and WinHTTP; redacted shape
only, no ticket or account values were recorded.

- **The request (confirmed, 200 OK):**
  ```
  POST https://public-ubiservices.ubi.com/v3/profiles/sessions
  User-Agent: Massgate_175.2.0.13423
  Ubi-AppId: f68a4bb5-608a-4ff2-8123-be8ef797e0a6        (Ubisoft Connect's own id, even when starting Siege)
  Ubi-RequestedPlatformType: uplay
  Content-Type: application/json
  Cache-Control: private, no-cache, no-transform
  Pragma: no-cache, no-transform
  Authorization: steam t=<base64 of the raw serialized game_start 22.2 sub-message>
  {"rememberMe":true}
  ```
  The ticket is **all of `22.2`** as sent on the pipe (`{1: 2, 2: int, 3: 0, 4: 84, 5: 128 bytes}`, 143 bytes →
  192 base64 characters starting `CAIQ`), not `22.2.5`, `22.7` or `22.9`. The response carries `platformType`, `ticket`
  (≈3.5k characters), `twoFactorAuthenticationTicket`, `profileId`, `userId`, `nameOnPlatform`, `environment`, `expiration`,
  `spaceId` (Connect's `e17be87d-2996-4f3b-97c4-19bb2dae2933`), `clientIp`, `clientIpCountry`, `serverTime`, `sessionId`,
  `sessionKey`, `rememberMeTicket`. When the Steam account isn't linked the call returns 401 and the launcher logs
  `AccountsNotLinked`.
- **Direct (non-Steam) sign-in — verified (`captures/direct-login.jsonl`, lines 16–17 and 78–79):** two real Ubisoft
  Connect logins, one with "Keep me signed in" ticked and one without. `upc.exe` never sees the email, password, 2FA code
  or CAPTCHA: **`UplayWebCore` shows Ubisoft's web login form** and hands `upc.exe` a UbiServices ticket, which `upc.exe`
  exchanges for its own session. Both times `upc.exe` itself sent exactly this, and nothing else to
  `/v3/profiles/sessions`:
  ```
  POST https://public-ubiservices.ubi.com/v3/profiles/sessions
  User-Agent: Massgate_175.2.0.13423
  Ubi-AppId: f68a4bb5-608a-4ff2-8123-be8ef797e0a6
  Ubi-RequestedPlatformType: uplay
  Content-Type: application/json
  Cache-Control: private, no-cache, no-transform
  Pragma: no-cache, no-transform
  Authorization: ubi_v1 t=<3518-character ticket, starting "ewogICJ2ZXIi" = base64 of "{\n  \"ver\"">
  {"rememberMe":false}                                  (20 bytes, the same with the box ticked or not)
  ```
  → `200` with `maskedPhone`, `platformType`, `ticket` (3518 characters), `twoFactorAuthenticationTicket: null`,
  `profileId`, `userId`, `nameOnPlatform`, `environment`, `expiration`, `spaceId` (`e17be87d-…`), `clientIp`,
  `clientIpCountry`, `serverTime`, `sessionId`, `sessionKey`, **`rememberMeTicket: null`**, `codeGenerationPreference`
  (array), `codeCommunicationPreference`. So the remember-me ticket, if any, lives on the web side, not in `upc.exe`.
  daisy-daemon sends the identical request in `DirectAuth::exchange_ubi_ticket` (with `rememberMe` as asked).
- **How `daisy-daemon login` uses that:** it opens Ubisoft's account login page
  (`https://www.ubisoft.com/en-us/account/login`; the older `connect.ubisoft.com/login?appId=314d4fef-…` URL errored
  before showing the form; `DAISY_LOGIN_URL` overrides it) once, in an InPrivate WebView2
  window with a throwaway profile, and reads the page's own `POST /v3/profiles/sessions` answers
  (`WebResourceResponseReceived`); if it reaches `/ready` without one, it reads the web app's `localStorage`
  `PRODloginData`. The window closes on the first answer carrying a sign-in. A captured `rememberMeTicket` is checked
  with an `rm_v1` refresh under Connect's app id and saved; otherwise the `ticket` is exchanged with
  `ubi_v1 … {"rememberMe":true}`. If that still yields `rememberMeTicket: null` (as Ubisoft answered `upc.exe`'s
  `false`), nothing is saved and the person is told to tick "Keep me signed in" or use `login --cli`. **Verified
  live:** email/password and 2FA in the window, a `rememberMeTicket` captured and saved, and an `rm_v1` refresh with it
  under Connect's app id, followed by demux's game ticket for UNO (3352).
- **`run` and the launcher hand-off (verified live with UNO):** the started `UNO.exe` exits at once and hands off to
  `UbisoftGameLauncher.exe`, which sends `game_start` for the product with **no Steam block** (`has_steam=false`). With
  the pre-authenticated session that gets the normal handshake, and `run` keeps the pipes up as launcher mode does
  (instead of its 10 s self-relaunch wait) until the real game has connected and left.
- **How `upc.exe` starts a game (captured):** it does not start the game exe itself. It spawns the game launcher from
  its install directory (`HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher` `InstallDir`):

  ```
  "C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\UbisoftGameLauncher.exe" -gamelauncher_wait_handle <inheritable handle> -upc_uplay_id 3352 -upc_game_version 1 -upc_exe_path <b64 exe path> -upc_working_directory <b64 install dir> -upc_arguments <b64 game args>
  ```

  - `-upc_exe_path`, `-upc_working_directory` and `-upc_arguments` are standard base64 (with padding) of the UTF-8
    string. The working directory is the product's install directory (the registry `Installs\<id>` `InstallDir`), not
    the exe's directory. With no game arguments, `-upc_arguments` is the base64 of the empty string, which is an empty
    argument (`""`).
  - `UbisoftGameLauncher.exe` decodes these, sends `game_start` over the pipe (no Steam block), and spawns the game.
    If the game exe is started directly, it relaunches `UbisoftGameLauncher.exe` *without* `-upc_exe_path` and exits 0.
  - **Static analysis** (`UplayConnection.cpp`, the argument parser at `FUN_00425c30`):
    - `-gamelauncher_wait_handle` may be left out. It is only read when present, as a u64 handle value, and a flag
      records that it was given. **When given, it must be signaled** (see the gate below).
    - `-upc_uplay_id`, `-upc_game_version`, `-upc_steam_free_package_id` and `-upc_steam_required_product_id` are
      parsed as integers.
    - The `game_start` pipe name is `game_start_ipc_pipe_` + `-upc_session_id` (or `-uplay_session`), and the suffix is
      empty when neither is passed, as here.
    - Other mode flags: `-uplay_steam_mode`, `-uplay_oculus_mode`, `-upc_gfn_mode`, `-upc_wegame_mode`,
      `-upc_switch_mode`, `-upc_equinox_mode`.
- **What gates the game's `CreateProcess` (static analysis + verified locally):**
  - **The `game_start` messages:** `UbisoftGameLauncher.exe` embeds its descriptor (`proto_game_starter/game_starter.proto`,
    package `mg.protocol.game_starter`). Our three reply frames are `Downstream`. The first two are
    `push.updateHotKeysPush` (two hotkeys, F12 and Shift+F2). The third is `rsp.startGrantedRsp {overlayEnabled: true,
    windowedMode: false, overlayInjectionMethod: SDK, hotkeys}`. The other `Rsp` cases are `startDeniedRsp`,
    `discordRichPresence` and `closeSteamWebTicket`. Optional `StartGrantedRsp` strings `executablePath`,
    `workingDirectory`, `arguments`, `additionalArguments` and `uplayArguments` override or extend the command-line
    values. We send none of them.
  - **The handler** (`FUN_00424cd0` → `FUN_00424500`): `startGrantedRsp` builds the launch parameters. Then, **if
    `-gamelauncher_wait_handle` was given, it calls `WaitForSingleObject(handle, INFINITE)` and `CloseHandle`**, and
    only then creates the game process (`FUN_0041c220` → `FUN_00418830`, `GameStarter.cpp`). With
    `overlayInjectionMethod = SDK` (3), no `overlay.dll` is injected.
  - **The game's environment:** the launcher gives the game `UPC_GAME_STARTER_RUNNING=TRUE` and
    `UPLAY_ARGUMENTS=-upc_uplay_id <id> -upc_uplay_game_starter_id <launcher pid> -upc_overlay_disable_create_process_hooks
    -orbit_launcher_log_dir "<launcher dir>//logs/"`. It builds these itself, only when its own environment has no
    `UPLAY_ARGUMENTS`. It then waits for the game to exit and exits with it.
  - **Verified locally**, with a throwaway pipe server sending daisy's exact frames and `PING.EXE` as the game (no
    account or network involved):
    - *No handle:* the game is spawned at once.
    - *Handle never signaled:* the launcher hangs forever without spawning anything. This was the 18:31 live `run`.
    - *Handle signaled after the grant:* the game is spawned.
  - So `upc.exe` must signal the event once it has granted the start. daisy now does the same.
  - **Open:** in the 18:32 live `run` without a handle, the launcher exited 0 about 170 ms after the grant. It only does
    that once the game it spawned exits, so `UNO.exe` most likely started and quit almost at once, without opening any
    daisy pipe.
    - UNO is a Unity game. Its `UNO_Data\Plugins\x86_64\upc_r2_loader64.dll` loads `uplay_r264.dll` from the launcher's
      `InstallDir` (`SOFTWARE\Ubisoft\Launcher`).
    - What that SDK checks before it opens a pipe is the next thing to look at.
- **`daisy-daemon run` does the same:**
  - It looks for `UbisoftGameLauncher.exe` next to `daisy-daemon.exe` first, then in the launcher's `InstallDir`, and
    spawns it with exactly these flags.
  - Game arguments after `--` are joined into one command line, then encoded. Arguments that are empty or contain
    spaces or quotes are quoted.
  - For `-gamelauncher_wait_handle` it creates an inheritable, manual-reset, unsignaled `CreateEventW` event
    (`launch_gate.rs`). It **signals the event once the `game_start` grant has been written**
    (`AppState::wait_start_granted` → `launch_gate::release_on_grant`), and the game starter then creates the game
    process.
  - **Fallback:** without `UbisoftGameLauncher.exe`, it spawns the game exe directly in the exe's directory, as before.
  - **Overrides:**
    - `DAISY_GAME_LAUNCHER=<path>` uses that launcher; `DAISY_GAME_LAUNCHER=off` forces the direct spawn.
    - `DAISY_GAMELAUNCHER_WAIT_HANDLE=off` leaves out the wait handle.
- **`login --cli` (fallback, not captured):** the same request with `Authorization: Basic base64(<email>:<password>)`;
  when the account has 2FA the 200 answer has `ticket: null` and a `twoFactorAuthenticationTicket`, answered by
  repeating the request with `Authorization: ubi_2fa_v1 t=<that ticket>` and `Ubi-2FaCode: <code>`. These are the
  schemes UbiServices clients use in the wild; the real launcher never sends them (the web form does the equivalent),
  and a direct password sign-in may meet a CAPTCHA the CLI can't answer.
- **Refresh (`run`, not captured):** `Authorization: rm_v1 t=<rememberMeTicket>`, body `{"rememberMe":true}`; the answer
  may carry a new `rememberMeTicket`, which replaces the stored one. `run` then asks demux for the game ticket with no
  Steam proof (step 2 of the `ownership_service` exchange is skipped).
- **Dead ends (live runs before the capture):** `22.9`/`22.7`/`22.2.5` under Connect's id → `401 Steam ticket is invalid`;
  the same under Siege's id `e3d5ea9e-50bd-43b7-88bf-39794f4e3d40` → `403 The operation is not allowed`.
- **Siege's own ticket:** the game's `InitRsp.8` is a different, ≈684-character JWE (`{"enc":"A128CBC","int":"HS256",
  "typ":"JWE",…}`), not the ≈3.5k-character launcher ticket. It comes from demux (see below), and daisy-daemon fetches it
  there after sign-in (`dmx.rs`); if that fails, the game gets the launcher ticket instead.
  The real launcher also hands the game Siege's app id `e3d5ea9e-50bd-43b7-88bf-39794f4e3d40` as `InitRsp.22 {1: <id>}`.
  Without it the game can't use UbiServices: UNO (3352) logged `Request Stats Operation failed, netResult
  UbiServicesAsyncResultFailure` when 22 was missing. daisy-daemon takes the app id from demux's owned-games list (see
  [Owned games](#owned-games-ownership_service-initializersp)) for any product, and falls back to its built-in table
  (Siege only) when demux is off or the list has no app id. The rest of `InitRsp.11`–`23` in `siege-1`: `11 {1: 0}`, `12: 0`, `14 {1: 0}`,
  `15 {1: 1, 2: 3}`, `16 {1: int, 2: int, 3: 1065353216 (= 1.0f)}`, `17 {1: <savegame dir>}`,
  `18 {1: repeated UUIDs, 2: 1}`, `19 {1: 1, 2: 0}`, `20 {2: 1}`, `21 {1: repeated UUIDs, 2: 1}`, `22 {1: app id}`,
  `23` empty. Meanings are unknown except 17 and 22.
- **`InitRsp.17` (savegame directory):** a nested message `{1: string}` (107 bytes captured: `0a 69` + 105 characters),
  not a plain string: `C:/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/savegames/<Account.1>/1843/`. That is
  the launcher's install directory with forward slashes, `savegames/`, the same UUID as `InitRsp.2.1` (the profile
  id), the product id, and a trailing slash. In launcher mode daisy-daemon sends `<its own directory>/savegames/<profile
  id>/<product>/` (it sits at `upc.exe`'s path, so that is the same directory; `DAISY_LAUNCHER_DIR` overrides it). In
  `run` mode: `DAISY_LAUNCHER_DIR` if set; else the Ubisoft launcher's install directory (registry `InstallDir`) if
  `<it>/savegames/<profile id>/<product>/` already exists, so someone switching from Ubisoft Connect keeps their saves
  (UNO started as a new player when pointed elsewhere); else `%LOCALAPPDATA%\daisy` (`DAISY_DATA_DIR`). It creates the
  directory before replying (best effort; a failure is logged and the path is still sent). The id must be letters,
  digits and `-`, or 17 is left out. daisy-daemon also sends 11, 12, 14, 15, 19 and 20 with the captured values. It
  leaves out 16 (looks machine-specific), 18 and 21 (UUID lists of unknown meaning) and 23.
- **No storage IPC:** in `siege-1`, Siege's `uplay_ipc` requests are only fields 1 (init), 8, 10 (×13), 20 and 23
  (×5); there are no storage requests on any pipe. Saves presumably go straight to the `InitRsp.17` directory.
  Live, Siege reached the "saved data conflict" screen with the demux ticket but no `17`, and neither choice got
  past it. That is why 17 was added.
- **Sniffing caveat (upc.exe start-up race):** upc.exe aborts with `FATAL DataUser.cpp: Cannot switch modes after
  logging in` when its Steam sign-in finishes before its start-up thread logs `Client launched` (every good run in
  `launcher_log.txt` has `Client launched` first). That start-up thread makes its own UbiServices GETs (`connecturls`,
  space `parameters`, 11–15 KB responses); a hook that forwarded those responses slowed it enough to lose the race.
- **`InitRsp.8` comes from demux.** The third capture saw the 684-character game ticket in a 712-byte response from
  `dmx.upc.ubisoft.com`, as protobuf field `2` (length 684) at offset 28. Later captures recorded the demux stream as
  u32-BE length-prefixed frames decoded schema-less, with tickets, UUIDs, emails, CD keys and other strings redacted.
- **Demux session (fourth capture, outer layer):** client sends `2 {4 {1: 13423}}` (launcher build), then
  `1 {1: 0, 2 {1 {3: <UbiServices ticket>}, 2: "uplay_pc", 4: 0}}` (authenticate) → `1 {1: 0, 2 {1: 1}}`; then
  `1 {1: 2, 3 {2: "ownership_service"}}` (open connection) → `1 {1: 2, 3 {1: 2, 2: 1}}` (connection id 2, ok).
  Service traffic then goes as `2 {1 {1: <connection id>, 2: <payload>}}`, and the payload is itself u32-BE framed
  protobuf (the recorder decodes it as `{"be32": [...]}`). On `ownership_service`, a 16-byte request gets the
  139 KB ownership list.
- **The game ticket exchange (fifth capture, inner layer, confirmed):** on `ownership_service` (opened as request 2,
  after `friends_service` as request 1) the real launcher sends, waiting for each answer:
  1. `1 {1: 1, 2 {2: 1, 3: 7, 5: 0}}` (initialize) → `1 {1: 1, 2 {1: 1, 2: <owned games>…}}` (≈139 KB, ≈190 ms);
  2. `1 {1: 2, 19 {1: <22.7 base64 Steam ticket, 128 chars>, 2: 0, 3 {1: 359550, 2: <22.9 hex, 480 chars>,
     3: <SteamID, 17 digits>}}, 30: <UbiServices ticket>, 31: <UbiServices session id>}` (the Steam proof) →
     `1 {1: 2, 18 {1: 1}}` (≈70 ms);
  3. about 3 s later, `1 {1: 3, 14 {1: 1843, 2: 0, 3: 1843}, 30: <UbiServices ticket>, 31: <session id>}` →
     `1 {1: 3, 13 {1: 1, 2: <game ticket>}}`, then the push `2 {6 {1: 1843}}` (presumably "game started").

  daisy-daemon (`crates/daisy-daemon/src/dmx.rs`) connects to `dmx.upc.ubisoft.com:443` (TLS, webpki roots), sends the version push,
  authenticates (request 0), opens `ownership_service` (request 1) and replays steps 1–3 with the same inner ids,
  waiting for each answer. Step 2 is skipped (with a warning) when `game_start` carried no `22.7`/`22.9`. Unrelated
  responses and pushes are skipped, service frames split across pushes are reassembled, and the socket is closed as
  soon as the ticket arrives. Each step is logged at `info` (`tcp connected`, `tls handshake ok`, `dmx
  authenticated`, `opened ownership_service conn_id=…`, `ownership initialized`, `steam ownership answered`, `got
  game ticket`, each with `ms` since the start), and the 15 s timeout reports the last completed step
  (`demux timed out; last completed step: …`). `DAISY_DMX_ADDR=host:port` points it elsewhere (TLS);
  `DAISY_DMX_ADDR=off` disables it. Logs show only lengths and result codes, never a ticket. *Open:* field `31`
  was a UUID in the capture; daisy-daemon sends the sign-in `sessionId` there (the profile id is also a UUID).
- **Demux TLS:** the server negotiates TLS 1.2 only (ECDHE-ECDSA-AES256-GCM-SHA384). rustls offering 1.3 + 1.2
  completes the handshake as 1.2 in ≈90 ms; OpenSSL 3.5's default ClientHello is dropped with an immediate EOF, so
  test with `openssl s_client -tls1_2`. There is no server greeting: the client speaks first.
- **Live, 2026-12-03:** the earlier client (ticket request first, initialize only after a refusal, no Steam proof)
  hit its 15 s timeout without saying where it stalled. Skipping steps 1–2 is the prime suspect, not confirmed; the
  per-step logs will say.
- **Response fields used:** `ticket` (→ `InitRsp.8`), `profileId`, `userId`, `nameOnPlatform`, `sessionId`, `expiration`,
  `clientIpCountry`.
- **Follow-up (unconfirmed):** `GET /v3/users/{userId}` with `Authorization: Ubi_v1 t=<ticket>`, `Ubi-SessionId`, `Ubi-AppId`
  for `username`, `email`, `country`. Best effort: if it fails, username falls back to `nameOnPlatform`, email to empty,
  country to `clientIpCountry`.
- Other UbiServices calls the real launcher makes (not needed by Siege as far as we know): `/v1/profiles/<id>/global/ubiconnect/playsession/api/sessions`,
  `/v3/profiles/me/events`, `/v1/profiles/<id>/playerAchievements/registrations/steam`.

## Where friends come from
**Not from the launcher.** Siege never asked upc for a friend list; it gets friends from Ubisoft itself using the ticket from InitRsp, and only asks upc for the friends' **avatars** (`10 → 7`).

The launcher itself (for its friends list and Daisy's overlay) gets them from demux's `friends_service`, below.

## Friends and presence (demux `friends_service`)
Schema: `proto_friends/friends.proto`, package `mg.protocol.friends`. Read from the `FileDescriptorProto` in a running
`upc.exe` (build 13423; the file on disk is packed). Exact, not inferred. Capture: `captures/uno-denuvo.jsonl`
L33–L90 (the real launcher, UNO started from it). daisy-daemon: `crates/daisy-daemon/src/friends.rs`.

**Messages used** (all fields proto2 `optional`/`required`; names in brackets are ours):
- `Upstream {1: Req}`, `Downstream {1: Rsp, 2: Push}`. `Req`/`Rsp` share tags: `1 request_id`, `4` accept
  friendship, `7` decline, `9` request friendship (deprecated), `10` find, `13` SetGame, `14` JoinGameInvitation,
  `17` RequestFriendships, `18` SetActivityStatus, `20` DeclineGameInvite, `22` Initialize (others exist: blacklist,
  nicknames, favourites, `UbiTicketRefreshReq`).
- Actions: `AcceptFriendshipReq {1: Friend}` / `DeclineFriendshipReq {1: Friend}` → `{1: ok}`;
  `RequestFriendshipsReq {1: [Friend]}` → `{1: [ok]}` (one bool per friend); `JoinGameInvitationReq {1: account_id_to,
  3: Game, 2?: deprecated_product_name}` → `{1: ok}`; `DeclineGameInviteReq {1: account_id}` (the inviter) →
  `{1: success}`. A `Friend` in a request carries only `account_id`.
- `GameSession {1?: game_session_id (u64), 4?: game_session_id_v2, 2: game_session_data, 3: joinable, 5?: size,
  6?: max_size}`, carried inside `Game.game_session` as its encoded bytes.
- `PushJoinGameInvitation {1: JoinGameInvite {1: account_id_from, 3: Game, 2?: deprecated_product_name}}` (`Push.3`):
  a friend invited us.
- `InitializeReq {1: proto_version, 2?: Game, 4: activity_status, 5: ubi_ticket, 6: localization, 7: is_staging,
  8: sessiond_id}` (sic) → `InitializeRsp {1: success, 2: [Relationship]}`.
- `Relationship {1: blacklisted, 2: Friend, 3: relation, 4: deprecated_change_id, 5: change_date}`;
  `relation`: `0` NoRelationship, `1` PendingSentInvite, `2` PendingReceivedInvite, `3` Friends.
- `Friend {1: account_id (profile UUID), 2: name_on_platform, 3: nickname, 4: isFavorite}`.
- `Status {1: Friend, 2: online_status, 3: Game, 5: voip, 6: activity_status, 7: localized_rich_presence}`;
  `online_status`: `0` Offline, `1` Online, `2` InGame; `activity_status`: `0` Normal, `1` Away, `2` Busy, `3` Invisible.
- `Game {1: uplay_id, 2: game_session, 3: product_name}`.
- `Push {1: PushUpdatedRelationship {1: Relationship}, 2: PushUpdatedStatus {1: Status, 2: is_initial_status},
  3: join_game_invitation, …}`.
- `SetGameReq {1?: Game}` → `{1: success}`; `SetActivityStatusReq {1: activity_status}` → `{1: success}`.

**Captured exchange** (inner payloads, inside demux's `2 {1 {1: <conn>, 2: <u32-BE framed>}}`):
1. demux open `friends_service` (the launcher opens it first, as demux request 1);
2. L36: `Req {1: 2, 22 {1: 1, 4: 0, 5: <ticket>, 6: "en-US", 7: 0, 8: <session id>}}`, 3596 bytes on demux;
3. L42: `InitializeRsp {1: 1, 2: [...]}`: 13 friends (`relation 3`, with names) and 2 blocked players (`blacklisted`,
   `Friend` with the id only);
4. L43–46: one `PushUpdatedStatus` per online friend (e.g. `InGame`, `Game {1: 635, 3: <32-byte name>}`; `Offline`);
5. L47: `SetGameReq {}` (18 bytes on demux: not in a game); L77: `SetGameReq {Game {1: 3352, 3: "UNO"}}` (28 bytes) once
   UNO ran; L85: `SetGameReq {}` again after it quit.

The real launcher's `GET /v3/profiles/<id>/friends` (UbiServices REST) was only seen as a request line; its response
was not captured, so it isn't used.

**Keep-alive:** the connection is what keeps us online to friends and is held open. The client sends demux's
`KeepAlivePush`, `Upstream {2: Push {3: {}}}` = `12 02 1a 00` (`captures/dl.jsonl` L76, about 100 s after open);
daisy-daemon sends one every 60 s. Demux's `ConnectionClosedPush` (`Downstream {2: Push {2: {1: reason}}}`, e.g.
`MultipleLogin`) ends the connection.

**daisy-daemon:** once it has a session (launcher mode: after the Steam sign-in; `run`: at once) it connects, sends
`InitializeReq` showing the presence the overlay picked (default `Online`), `SetGameReq {}`, and folds the list and
every status push into `FriendsUpdated` events on the control pipe. A drop reconnects after 5 s, doubling up to 5 min;
the back-off only starts over after a connection stayed up 30 s, so a server that keeps kicking us (`MultipleLogin`)
isn't retried every 5 s. A new session or `RefreshFriends` reconnects at once (a fresh `InitializeRsp`); the old socket
is closed first. `SetPresence` sends
`SetActivityStatusReq` at once (or initializes with it on the next connection). Logs carry counts, lengths and result
codes only: never a ticket, session id or friend name. `DAISY_FRIENDS=off` disables it (as does `DAISY_DMX_ADDR=off`).

- **Ours** (`SetPresence` → `activity_status`): `Online` → `0` Normal, `Away` → `1` Away, `DoNotDisturb` → `2` Busy,
  `Invisible` (and `Offline`) → `3` Invisible.
- **A friend's** (`Status` → `PresenceStatus`): `online_status 0` or `activity_status 3` → `Offline`; else `1` → `Away`,
  `2` → `DoNotDisturb`, `0` → `Online`. `online_status 2` (InGame) adds `game {product_id, name}` unless offline.

`daisy-daemon friends [--account <id_or_name>] [--json]` takes one look: it signs in, connects **as Invisible** (so
friends don't see the account come online), waits 3 s after the last status push (15 s at most in all), prints the
list on stdout, and disconnects. Only counts go to the log.

**Actions (daisy-daemon):** the overlay's accept / decline / add friend / invite buttons arrive as control-pipe actions
(below) and go out on the open connection as `Req.4` / `Req.7` / `Req.17` / `Req.14` / `Req.20` with the next request
id. The answer with that id settles it: `ok`/`success` `true` (for `RequestFriendshipsRsp`, every entry `true`) is
success, anything else "refused". No answer within 20 s, the connection dropping first, or no connection at all fail
it with a message for the toast; nothing is retried. The friends list itself changes only through Ubisoft's own pushes
(`PushUpdatedRelationship`), never locally. Add friend first resolves the typed name with UbiServices
`GET /v3/profiles?nameOnPlatform=<name>&platformType=uplay` (`Ubi-AppId`, `Ubi-SessionId`, `Authorization: Ubi_v1 t=…`;
`404` or an empty `profiles` list = no such player; only a `uplay` profile whose `nameOnPlatform` matches exactly,
ignoring case and surrounding spaces, counts — never a near match, since a friend request to the wrong person can't be
taken back); ourselves and existing friends are refused before anything is sent. Behind the
`ProfileLookup` trait (`profiles.rs`), so tests use a fake.

**Open:** `SetActivityStatusReq` is from the schema and not yet captured on the wire, and **neither are any of the
actions** (`Req.4/7/14/17/20`) or `PushJoinGameInvitation`: their tags and fields are the schema's, the request-id
correlation is assumed to work as for `InitializeReq`. `Req.17` is used instead of the deprecated `Req.9`. The
`/v3/profiles?nameOnPlatform` response was not captured either (its shape is the documented
`{"profiles": [{"profileId", "userId", "platformType", "nameOnPlatform"}]}`). `UbiTicketRefreshReq` is not sent, so a
connection that outlives its ticket relies on reconnecting with a refreshed session. `SetGameReq` with the running
game is not sent yet. A second demux connection next to a running Ubisoft Connect for the same account may be closed
with `MultipleLogin`; not tested.

## Avatars
- **Request** `10 {1 {1: req_id, 2: profile id (UUID string), 3: size}}`. Siege sent 13 of these on start-up, all size `2`.
- **Size enum:** `2` = 128×128 (65,536 bytes, confirmed). `1` = 64×64 and `3` = 256×256 are inferred from the UPC SDK's
  `64x64` / `128x128` / `256x256` avatar sizes and have not been seen on the wire.
- **Source:** `https://ubisoft-avatars.akamaized.net/<profile id>/default_256_256.png` (also `default_146_146.png`)
  answers `200 image/png` with no authentication. The PNG may be RGBA or grey+alpha. Scaled down to 128×128, it matches
  the launcher's bytes.
- daisy-daemon (`avatars.rs`) fetches the 256×256 PNG, scales it to the requested side, and sends BGRA. It caches each
  `(profile, size)` for the session, including "no avatar" after a 404 or undecodable image; timeouts and 5xx are retried
  on the next request. A failure is answered with empty pixels (`result 1`). Profile ids that aren't
  `[A-Za-z0-9-]` are never fetched. `DAISY_AVATAR_URL` overrides the CDN base URL (`off` disables avatars).

## Overlay (`uplay_ipc`)
Source: `captures/overlay.jsonl`, the real launcher with Siege at the main menu; the player opened the overlay from
Siege's "Open Overlay" button, then closed it.

- **`IpcReq.9` OverlayShowReq** `9 {1 {1: req_id, 2: section}}`. Section `1` = home (the only value seen; other values
  presumably open other pages). Captured: `4a080a060880803c1001` = `req_id 983040` (`15 << 16`), section `1`.
- **`IpcRsp.6.1` OverlayShowRsp** `6 {1 {1: req_id, 2: result}}`, result `1` = ok. Captured: `32080a060880803c1001`. The
  reply only accepts the request; the overlay's state is announced separately.
- **`IpcRsp.6.7` OverlayStateChangedPush** `6 {7 {1: state}}`: `2` = showing (`32043a020802`), `3` = hidden
  (`32043a020803`). Unprompted, and sent to **every** open `uplay_ipc` connection, not only the one that asked.
  While it says showing, the game gives up the mouse cursor; hidden gives it back.
- About 50 ms after `Hidden (3)`, Siege sends `ProductReq` (`23`) to refresh its product list.
- Tags `8`/`5` (the request `8 {3 {1: req_id, 2: 6}}` seen at start-up) were first guessed to be the overlay; they
  aren't, and their meaning is still unknown. daisy-daemon keeps answering them as before.

**daisy-daemon:** answers `IpcReq.9` at once with `IpcRsp.6.1` (result `1`) and tells `daisy-app` over the control pipe
(`OverlayShowRequested`, with the asking connection's pid from its `InitReq`). `daisy-app` draws the overlay (an
external window; nothing is injected into the game) and reports `SetOverlayOpen`. If that changes the state,
daisy-daemon pushes `OverlayStateChangedPush` (`2` or `3`) to every `uplay_ipc` connection that has had its `InitRsp`
(a command that changes nothing pushes nothing). A connection whose `InitRsp` goes out while the overlay is open is
sent `2` right after it. If the last `daisy-app` client disconnects while the overlay is open, daisy-daemon pushes
`3` itself, so the game never keeps a hidden cursor.

`section` is `uplaydll.OverlaySection`: `0` Show, `1` Home, `2` Achievements, `3` Actions, `4` Chat, `5` Friends, `6`
Party, `7` Rewards, `8` Shop, `9` ProductActivation, `10` PendingGameInvites, `11` Challenges, `12` GameOptions.
`daisy-app` opens the matching panel (`2` Achievements, `4` Chat, `5`/`6`/`10` Friends, `7` Rewards, `11` Challenges,
`12` Settings; the others just open the overlay). UNO's "invite friends" button sends section `5`: that only opens
Friends; it is **not** a friend picker (those are below).

## Friend pickers and game invites (`uplay_ipc`)
Schema: `mg.protocol.uplaydll` (`proto_uplaydll/UplayDll.proto`), decoded from the `FileDescriptorProto` embedded in
`uplay_r264.dll`; exact, not inferred. Types: `crates/daisy-daemon/src/social.rs`. **None of these exchanges has been
captured from a real game yet:** the tags and fields are the schema's; when a game sends what, and what it does with
our answer, is our reading of it.

- **`Req.7 FriendsReq`:**
  - `.5 ShowFriendSelectionUIReq {1: requestId, 2?: {1: [allowedAccountIds]}}` → `Rsp.4 FriendsRsp.7
    ShowFriendSelectionUIRsp {1: requestId, 2?: success {1: accountId} | 3?: cancelled {} | 4?: emptyList {}}`. One
    friend. `emptyList` at once if no friend (within `allowedAccountIds`, when given) exists.
  - `.9 ShowInviteFriendsToGameUIReq {1: [allowedAccountIds]}`: no answer; the friends picked (up to 8) are invited
    by us (`JoinGameInvitationReq`, as below).
  - `.8 InviteFriendToGameReq {1: requestId, 2: accountId}` → `FriendsRsp.8 {1: requestId, 2: OperationResult}`.
  - `.14 FriendsGameInviteAcceptReq {1?: inviteId, 2?: isAccepted}`: the game answering an invite we pushed.
  - Pushes: `FriendsRsp.13 FriendsGameInvitePush {1?: inviteId, 2?: fromAccountId}`; `FriendsRsp.3
    FriendsGameInviteAcceptedPush {1: GameSession {1: id (u64), 2: data, 3?: joinability}, 2: accountId}`.
- **`Req.9 OverlayReq.7 OverlayShowFriendSelectionReq {1: requestId, 2: [userIds]}`** → `Rsp.6 OverlayRsp.6
  OverlayShowFriendSelectionRsp {1: requestId, 2: OperationResult, 3: [selectedIds]}` (a cancel is `ok` with no ids).
  Up to `len(userIds)` picks (8 if empty).
- **`Req.24 MultiplayerReq`:** `.1 MultiplayerSessionSetReq {1: requestId, 2?: MultiplayerSession}`, `.2
  MultiplayerInviteReq {1: requestId, 2: userId}`, `.4 MultiplayerInviteAnswerReq {1: requestId, 2: senderId,
  3: isAccepted}` → `Rsp.16 MultiplayerRsp.1/.2/.3 {1: requestId, 2: OperationResult}`. Pushes `.4
  MultiplayerInviteReceivedPush {1: senderId, 2: session}`, `.5 MultiplayerInviteAcceptedPush {1: senderId,
  2: session}`. `MultiplayerSession {1: id (string), 2: joinability (1 Closed, 2 InviteOnly, 3 FriendsOnly, 4 Open),
  3: size, 4: maxSize, 5?: internalData}`.
- **`Req.5 SetGameSessionReq {1: GameSession}` / `Req.6 ClearGameSessionReq {}`**: the session friends join (no
  answer). `GameSession.joinability`: `0` JoinableByFriends, `1` InviteOnly, `2` Closed.
- `OperationResult`: `1` ok, `2` invalidArgument, `3` connectionError, `4` notFound, `8` unavailable, `9` declined,
  `10` internalError, `11` unauthorized. `InitReq.9 subSystemMultiplayer` (bool).

**daisy-daemon:**
- *Pickers:* registers the request, tells `daisy-app` (`FriendPickerRequested`) and opens the in-game overlay. The
  answer is whatever the overlay submits (`SubmitFriendPicker`), checked first: friends only, within the allowed list
  and the pick limit; a refused submission leaves the picker open. It is cancelled (`cancelled` / empty selection) when
  the last overlay client leaves, or 15 s after the request if no overlay is connected; dropped silently if the game's
  connection closes.
- *Our session:* `SetGameSessionReq` / `MultiplayerSessionSetReq` (answered `ok`) set it, `ClearGameSessionReq` clears it,
  and so does the game connection that set it closing (later invites never point at a lobby that is gone). Every invite we send carries it in `Game.game_session` (`GameSession.id` → `game_session_id`, `data` →
  `game_session_data`; a `MultiplayerSession`'s string `id` → `game_session_id_v2`, `internalData` →
  `game_session_data`, plus `size`/`maxSize`; joinable unless `Closed`).
- *Invites out:* `InviteFriendToGameReq`, `MultiplayerInviteReq`, the invite picker and the overlay's Invite button all
  become `JoinGameInvitationReq {account_id_to, Game {uplay_id: <product>, game_session}}`; the game's answer maps
  Ubisoft's: ok → `1`, no `friends_service` connection → `8` unavailable, connection dropped or no answer within 20 s →
  `3` connectionError, refused → `10` internalError.
- *Invites in:* `PushJoinGameInvitation` becomes `GameInviteReceived` (a newer invite from the same friend replaces
  the older one). If it is for the running product, the game gets `FriendsGameInvitePush` (or
  `MultiplayerInviteReceivedPush` on a connection whose `InitReq` set `subSystemMultiplayer`). Accepting (from the
  overlay, `FriendsGameInviteAcceptReq` or `MultiplayerInviteAnswerReq`) hands the friend's session to every ready game
  connection (`FriendsGameInviteAcceptedPush` / `MultiplayerInviteAcceptedPush`); declining sends `DeclineGameInviteReq`.
  An accept is checked before anything happens: an invite for another product, or one accepted while no game is
  connected, is refused with a message and stays open (it can be accepted once the game runs, or declined). A
  successful accept, and any decline (even if Ubisoft couldn't be told), closes it (`GameInviteClosed`). A new account
  session (the `friends_service` connection starting over) closes every open invite.

## Daisy control pipe
`\\.\pipe\terminal_<session>_daisy_control` (`daisy_ipc::control_pipe_name`), served by daisy-daemon for `daisy-app`.
Not a Ubisoft pipe. Newline-delimited JSON, one object per line, tagged by `"type"`; types live in `crates/daisy-ipc`.
No tickets, emails, CD keys or other secrets cross it. It is optional: if daisy-daemon can't create it (the name is
taken) or its accept loop fails, that is logged and the game pipes keep running without it.

- **Daemon → app (`DaemonEvent`):**
  - `Snapshot {session, active_game_pids, product_id, overlay_open, friends, requests, presence, pickers, invites,
    overlay_surfaces, …}` (`overlay_surfaces`: see [In-game surface](#in-game-surface-uplay_overlay_ipc_pipe_)):
    first line on every connection, and the answer to `RequestSnapshot` (also sent if the client falls behind, see
    below). `session` is `{profile_id, display_name, username}` or `null` before sign-in. `friends`, `requests`,
    `presence`, `pickers` and `invites` default to `[]`, `[]`, `"Online"`, `[]` and `[]` when missing (older daemons).
  - `FriendPickerRequested {picker}` / `FriendPickerClosed {picker_id}`: a game wants a friend picked; `picker` is
    `{picker_id, game_pid?, product_id, allowed?: [profile_id], max_picks, purpose: "Select" | "Invite"}` (`allowed`
    empty = any friend). Closed once answered, cancelled, or the game went away.
  - `GameInviteReceived {invite}` / `GameInviteClosed {invite_id}`: `invite` is `{invite_id, from_profile_id,
    from_name, product_id, product_name?}`.
  - `ActionResult {action_id, action, ok, message}`: the answer to an action (below), sent **only to the client that
    sent it**. `action` is the action's kind (`AcceptFriendRequest`, `DeclineFriendRequest`, `AddFriend`,
    `SendGameInvite`, `RespondGameInvite`, `SubmitFriendPicker`); `message` is for people (a toast), e.g.
    `"You and Corvid are now friends"` or `"Couldn't invite Vireo: Ubisoft didn't answer in time"`.
  - `FriendsUpdated {friends, requests}`: the friends list or a friend's status changed (only when something did).
    `friends`: `[{profile_id, display_name, presence, game?: {product_id, name?}, favorite?}]`, sorted online, in game,
    away, offline (favourites first, then by name); `presence` is `Online`, `Away`, `DoNotDisturb` or `Offline` (an
    invisible friend is `Offline`). `requests`: incoming friend requests, `[{profile_id, display_name}]`.
  - `OverlayShowRequested {section, game_pid}`: the game sent `IpcReq.9`. `game_pid` is `null` if that connection had
    not sent `InitReq`.
  - `SessionUpdated {session}`: UbiServices sign-in succeeded.
  - `GamePidsUpdated {active_game_pids}`: the pids of `uplay_ipc` connections that sent `InitReq` changed (sorted).
  - `OverlayStateChanged {open}`: the overlay state changed, by a `SetOverlayOpen` or by the daemon's own close when
    the last client left. Not sent when a command changes nothing.
- **App → daemon (`UiCommand`):** `SetOverlayOpen {open}` (push `2`/`3` to the game), `RequestSnapshot`,
  `SetPresence {status}` (`Online`, `Away`, `DoNotDisturb` or `Invisible`; `Offline` means `Invisible`; re-sent by
  `daisy-app` on every reconnect) and `RefreshFriends` (reconnect `friends_service` for a fresh list). Lines that
  don't parse are logged (length only) and ignored; invalid UTF-8 is replaced, and lines over 64 KiB are dropped
  unbuffered. None of these disconnects the client.
- **Actions (app → daemon), each answered by one `ActionResult` with its `action_id`** (chosen by the app; unique per
  client): `AcceptFriendRequest {action_id, profile_id}`, `DeclineFriendRequest {action_id, profile_id}`,
  `AddFriend {action_id, name}` (a Ubisoft name; looked up first), `SendGameInvite {action_id, profile_id}` (a friend,
  to the running game), `RespondGameInvite {action_id, invite_id, accept}` and `SubmitFriendPicker {action_id,
  picker_id, selected: [profile_id]}` (empty = cancel). Actions run concurrently; the client's other commands and
  events keep flowing meanwhile. `daisy-app` answers an action itself (`ok: false`, "Not connected to daisy-daemon")
  when it can't be sent.
- A client that falls behind (more than 64 queued events) loses the queued events and gets a fresh `Snapshot` instead.
- Logs on either side name only kinds, ids the daemon made up (`action_id`, `picker_id`, `invite_id`) and counts:
  never a profile id, friend name or typed name.

## In-game surface (`uplay_overlay_ipc_pipe_`)
`crates/daisy-daemon/src/overlay.rs`, `overlay_proto.rs` (package `mg.protocol.overlay`, field numbers read from the
installed `overlay64.dll`'s embedded descriptor). Ubisoft's signed `overlay64.dll` (32-bit games: `overlay.dll`) gets
into the game one of two ways, `OverlayInjectionMethod` (`crates/daisy-daemon/src/overlay_method.rs`), sent in
`StartGrantedRsp.8`, `InitProcessRsp.4` and `InitRsp.15.2`:
- `SDK` (3): the game's `uplay_r2*.dll` loads it inside `UPC_Init`. The DLL hooks swap chain *creation*, so this only
  works for games that initialize the SDK before creating their device (Siege); a Unity game like UNO connects and
  never sends `StartReq`.
- `Default` (2): Ubisoft's signed game starter (`UbisoftGameLauncher(64).exe`) loads it into the suspended game process
  it is creating. Daisy loads nothing into the game itself.

The method follows Ubisoft Connect: the product configuration's `overlay_injection_method:` (six of 413 configurations
have it, all `sdk`, Siege among them), else `Default`. Configurations are kept in `<data dir>\overlay-injection.json`
from each ownership list (launches and `library`), since `StartGrantedRsp` can't wait for demux; a product not seen yet
gets `SDK` on Steam or if it is a known `sdk` product, else `Default`. A game that never asked the game starter gets
`SDK`. The DLL hooks the game's own swap chain and composites
a BGRA buffer daisy-daemon shares with it. Daisy injects nothing: `daisy-app` draws into that buffer, the game draws
it, so it shows inside exclusive-fullscreen games without minimizing them or taking focus.

**Live (Siege, UNO; `daisy-daemon` POC logs):** the DLL connects ~1 ms before the game's `InitReq` and never retries,
so `listen` binds this pipe synchronously when the session starts (on the game's `uplay_api_process` register, 10–25 ms
before `InitReq`) and drops it at teardown; dormant, it doesn't exist. Siege sent `StartReq 1920x1080` ~17 s after
connecting; UNO connected but never sent `StartReq`. Key messages arrive only while the UI is open; clicks always;
mouse buttons are `0` left, `2` right; `FocusEvent` false/true on Alt+Tab.

**DLL ↔ daemon:**
- `StartReq {width, height, pid}` → a new zeroed surface; `StartSuccessRsp {shared_memory_name,
  shared_memory_mutex_name, product_id, ubiservices_application_id, ubiservices_space_id, virtual_controls_enabled:
  false}`, then `CursorChangePush` (arrow), then `UiOpenedPush` if the overlay is already open. Bad size →
  `StartFailureRsp`.
- `ResizeReq` → a new surface (new generation), `ResizeSuccessRsp {names}`; the old one is dropped.
- Frames: daemon `ViewUpdatedRsp {dirty rects, version}` → DLL copies → `BufferReadyReq`. One update in flight; rects
  that arrive meanwhile are merged (over 8 → their bounding box) and go out on the next `BufferReadyReq`.
- `UiOpenedPush` / `UiClosedPush` follow `SetOverlayOpen` (and the daemon's own closes): open, the game hands its input
  to the overlay; closed, it keeps it.
- `CloseUiReq` (Esc in game) and `FocusEventReq {focus: false}` while open close the overlay
  (`OverlayStateChanged {open: false}` to every app).
- `RefreshUiReq` re-announces the whole surface; `UpdateFpsReq` is ignored; `VideoFrameReadyReq` (16) is video capture,
  not overlay frames, and is ignored like the screenshot and streaming requests.
- The DLL's connection is not a game connection: it doesn't hold a `listen` session open.

**Daemon ↔ `daisy-app` (control pipe JSON, `crates/daisy-ipc`):**
- Events: `OverlaySurfaceUpdated {surface}` (a surface was created: start or resize; replaces any earlier one for that
  `game_pid`), `OverlaySurfaceClosed {game_pid, generation}` (unmapped by the daemon; close your handles),
  `OverlayFrameConsumed {game_pid, generation}` (the DLL copied the last frame and nothing is pending: the next
  `OverlayFrameReady` goes straight out), `OverlayInput {game_pid, input}` (only while open; `input` is tagged by
  `kind`: `Key {message, w_param, l_param}` (raw Win32 `WM_*`, `l_param` bit 31 set on key-up), `MouseMove {x, y}` (at
  most one per 4 ms; the held-back last one arrives before any other input), `MouseDown|MouseUp|MouseDoubleClick
  {button}`, `Wheel {dx, dy}`, `ImeCommit {text}`, `ImeComposition {text, start?}`, `ImeCancel`, `ImeCandidates
  {candidates, selected?}`). `Snapshot.overlay_surfaces` lists the live surfaces (sorted by `game_pid, generation`).
- `surface`: `{game_pid, generation, width, height, mapping_name, mutex_name}`; names are
  `daisy_overlay_view_<pid>_<generation>` / `daisy_overlay_mutex_<pid>_<generation>` in the session namespace (no
  `Global\`/`Local\` prefix). `generation` is unique per surface within a daemon run.
- Commands (not actions; no `ActionResult`): `OverlayFrameReady {game_pid, generation, dirty: [{x, y, width,
  height}]}` (empty = the whole surface; rects are clipped, a stale `generation` is ignored),
  `SetOverlayCursor {game_pid, cursor}` (a Win32 `IDC_*` id, e.g. `32512` arrow, `32513` I-beam, `32649` hand),
  `OverlayIme {game_pid, action}` (`{"kind": "ClearComposition"}` or `{"kind": "SelectCandidate", "index"}`).
- Layout: a pagefile-backed mapping of exactly `width * height * 4` bytes, no header, top-down rows, stride
  `width * 4`, BGRA8 premultiplied alpha (fully transparent = all zeroes: the game shows through).
- Drawing: `OpenFileMappingW(FILE_MAP_WRITE)` + `MapViewOfFile`, `OpenMutexW(SYNCHRONIZE | MUTEX_MODIFY_STATE)`;
  per frame `WaitForSingleObject(mutex, ~100 ms)` (`WAIT_ABANDONED` counts as acquired; on timeout skip the frame),
  write, `ReleaseMutex` on the same thread, then `OverlayFrameReady` with the changed rects.
- When the last `daisy-app` leaves, every surface is wiped to transparent (and the overlay closed); when the DLL goes
  away, its surface is unmapped, `OverlaySurfaceClosed` is sent, and an open overlay closes if no other surface is up.

## Overlay auto-start (`daisy-app` from `daisy-daemon`)
`crates/daisy-daemon/src/overlay_spawn.rs`. In both `serve` (launcher) and `run` modes, daisy-daemon starts
`daisy-app.exe` while a game is connected on `uplay_ipc`, unless `DAISY_OVERLAY=off` (also `0`, `false`, `no`) or a UI
is already connected to the control pipe. The exe is `DAISY_APP_EXE` if that names a file, else `daisy-app.exe` next to
`daisy-daemon.exe`; with neither, nothing is started (logged once). A `daisy-app` the user started gets 1.5 s after
daisy-daemon starts to reconnect before ours is launched. If ours exits while the game still runs, it is restarted
after 1 s, then 2 s, then 4 s, and then left off for the rest of that game; a `daisy-app` that ran 30 s before exiting
starts the count over, and so does each new game connection. A launch error is not retried until the next game.

- It runs without a console window (`CREATE_NO_WINDOW`) and with `--daemon-pid <daemon pid>`; `daisy-app` then quits
  when that process exits or when its control pipe closes after having connected.
- It is created suspended (`CREATE_SUSPENDED`), put in a Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` held
  only by daisy-daemon, and only then resumed, so there is no window in which it could escape: if daisy-daemon dies in
  any way, Windows kills `daisy-app` with it. If the job can't be set up, the suspended process is terminated and the
  launch counts as failed.
- On a clean exit daisy-daemon stops its pipes (which makes `daisy-app` quit by itself), waits up to 3 s, then kills
  whatever is left.

`daisy-app` keeps its own settings (toasts, corner, FPS, HUD, hotkey, open panels and where they were dragged) in
`%LOCALAPPDATA%\daisy\overlay-settings.json` (`DAISY_DATA_DIR` overrides the directory), written atomically
(temporary file + rename) whenever they change, never mid-drag. A missing or corrupt file means defaults. If the
saved hotkey can't be registered at startup (another app holds it), `Shift+F2` is used for that run but the saved
choice is kept on disk and tried again next start; only picking a new hotkey in Settings replaces it.

Example: `{"type":"OverlayShowRequested","section":1,"game_pid":7084}` ← daemon; `{"type":"SetOverlayOpen","open":true}` → daemon.

## Denuvo (`uplay_aux_ipc_pipe_`)
Client: Ubisoft's `uplay_aux_r164.dll` (`uplay_aux_r1.dll` for 32-bit games), loaded by Denuvo-protected games. UNO
(`daisy-daemon run 3352`) connects the moment `UNO.exe` starts, sends `InitReq` and **blocks until it is answered** —
the reason this pipe is now always served (it used to be an accept-and-log stub). daisy-daemon: `crate::uplay_aux`.

### Schema (`mg.protocol.uplayauxdll`)
Decoded from the `FileDescriptorProto` embedded in `uplay_aux_r164.dll` (`proto_uplayauxdll/UplayAuxDll.proto`, file
offset `0xf37f0`, 1816 bytes, launcher build of 2026-11-18). Exact, not inferred. Same framing as every pipe.

```proto
syntax = "proto2";
package mg.protocol.uplayauxdll;

message DevArgs { optional bool uatOnly = 1; }
message InitReq { required uint32 uplayId = 1; optional DevArgs devArgs = 2; }
message InitRsp { required InitResult result = 1; optional uint32 uplayPID = 2; repeated uint32 addonsToValidate = 3; }

message InvalidateCachedTokenReq {}
message GetCachedOrFreshTokenReq { required bytes requestToken = 2; required bool secureDlcEnabled = 3; }
message GetBurnTicketReq         { required bytes requestToken = 2; }
message GetCachedOrFreshTokenRsp {
  required OperationResult result = 2; optional uint32 errorCode = 3;
  optional bytes gameToken = 4; optional bytes ownershipList = 5;
}
message GetBurnTicketRsp {
  required OperationResult result = 2; optional uint32 errorCode = 3;
  optional bytes burnTicket = 4; optional uint64 gracePeriodSec = 5;
}
message ActivateReq {
  optional InvalidateCachedTokenReq invalidateCachedTokenReq = 1;
  optional GetCachedOrFreshTokenReq getCachedOrFreshTokenReq = 2;
  optional GetBurnTicketReq getBurnTicketReq = 3;
}
message ActivateRsp {   // no field 1: InvalidateCachedTokenReq has no response message
  optional GetCachedOrFreshTokenRsp getCachedOrFreshTokenRsp = 2;
  optional GetBurnTicketRsp getBurnTicketRsp = 3;
}
message Req { optional uint32 requestId = 1; optional InitReq initReq = 2; optional ActivateReq activateReq = 3; }
message Rsp { optional uint32 requestId = 1; optional InitRsp initRsp = 2; optional ActivateRsp activateRsp = 3; }

enum OperationResult { ok = 1; invalidArgument = 2; connectionError = 3; }
enum InitResult { InitResult_Success = 1; InitResult_Failure = 2; InitResult_ReconnectRequired = 3; }
enum ErrorType {   // declared, referenced by no field; errorCode most likely carries it
  ErrorType_ActivationLimitExceeded = 1; ErrorType_ActivationFailed = 2; ErrorType_NoOnlineConnection = 3;
  ErrorType_NoOwnership = 4; ErrorType_Timeout = 5; ErrorType_InternalServerError = 6; ErrorType_ErrorDetailCodeOnly = 7;
}
```

UNO's first frame (payload, 7 bytes): `08 01 12 03 08 98 1a` = `Req { requestId: 1, initReq { uplayId: 3352 } }`.

### What daisy-daemon answers
- `InitReq` → `Rsp { requestId, initRsp { result: Success, uplayPID: <daemon pid>, addonsToValidate: [] } }`, at once (no
  sign-in wait). A `uplayId` other than the daemon's product is logged and accepted.
- `GetCachedOrFreshTokenReq` → the cached game token for this `uplayId` if the same `requestToken`/`secureDlcEnabled`
  was answered before, else asks the `DenuvoProvider` (and caches a success; failures aren't cached).
- `GetBurnTicketReq` → asks the `DenuvoProvider` (never cached).
- `InvalidateCachedTokenReq` → drops the cached token, replies `activateRsp {}` (empty; see open questions).
- With demux disabled the provider is `NoDenuvo`: `result: connectionError, errorCode: 3` (`NoOnlineConnection`),
  without waiting for a sign-in. With demux it is `DmxDenuvoProvider` (below), which gets the UbiServices session
  (waiting up to the `InitReq` timeout for it) plus `uplayId`, `requestToken` and `secureDlcEnabled`.
- Every `Rsp` echoes `requestId`. Undecodable/empty requests are logged (length only — tokens are secrets) and skipped.
- An open aux connection counts as a game connection for the idle-exit timer.

### Demux side: `GetOwnershipToken` + `denuvo_service` (captured)
Cold-cache UNO launch through the real launcher, `captures/uno-denuvo-cold.jsonl` (secrets reduced to their
lengths). The launcher's demux connection is long-lived: `ownership_service` was already open (conn 2) and
initialized (`InitializeReq`, L38 → L41) and had served the game ticket (`14`→`13`, L74/L75) before activation.

| Line | Dir | Demux frame (payload len) | Meaning |
|---|---|---|---|
| L50 | out | `1 {1: 3, 3 {2: "denuvo_service"}}` (22) | open `denuvo_service` (demux request 3) |
| L58 | in | `1 {1: 3, 3 {1: 3, 2: 1}}` (10) | opened: connection 3 |
| L85 | out | `2 {1 {1: 2, 2: be32(1 {1: 3, 28 {1: 3352}, 30: <ticket, 3518>, 31: <session id>})}}` (3587) | `GetOwnershipToken` on `ownership_service` |
| L86 | in | `2 {1 {1: 2, 2: be32(1 {1: 3, 27 {1: 1, 2: <JWE, 957>, 3: 1796412111}})}}` (992) | result 1, ownership token, expiry (unix s, +15 min) |
| L87 | out | `2 {1 {1: 3, 2: be32(1 {1: 1, 2 {1: <ownership token, 957>, 2: <requestToken, 1704>}})}}` (2690) | game token request on `denuvo_service` |
| L88 | in | `2 {1 {1: 3, 2: be32(1 {1: 1, 3 {1: <game token, 2356>}})}}` (2382) | the game token |

So `ownership_service` gains `OwnershipReq.28 {1: product}` → `OwnershipRsp.27 {1: result, 2: token, 3: expiry}`, carrying
`30`/`31` (UbiServices ticket and session id) like the other authenticated ownership requests; and `denuvo_service` is
`Upstream {1: Req {1: id, 2 {1: ownership token, 2: requestToken}}}` → `Downstream {1: Rsp {1: id, 3 {1: game token}}}`.
`requestToken` is the `uplay_aux` `GetCachedOrFreshTokenReq.requestToken`, passed through unchanged; the game token goes
back as `GetCachedOrFreshTokenRsp.gameToken`. Both blobs were printable (the sniffer labelled them `str`).

daisy-daemon (`dmx::fetch_denuvo_token`, `DmxDenuvoProvider`, enabled with demux — `DAISY_DMX_ADDR` not `off` — in
launcher mode and in `run`): a fresh demux connection per activation; authenticate (request 0), open `ownership_service`
(1) and `denuvo_service` (2), `InitializeReq` (ownership 1, as the real connection always is first), `GetOwnershipToken`
(ownership 2), then the denuvo request (denuvo 1). The tests check that placeholders of the captured lengths encode to
exactly the captured frame lengths (`tests/dmx_denuvo.rs`).

### Still not captured
1. **Failures**: `denuvo_service`'s and `GetOwnershipToken`'s error layouts (only success seen: `Rsp.3` with no result
   field). daisy-daemon treats a missing token as a refusal and tells the DLL `connectionError` with `errorCode`
   `NoOwnership` (ownership token refused), `ActivationFailed` (no game token), `NoOnlineConnection`/`Timeout`
   (transport) or `InternalServerError` (auth/open/protocol). The real launcher's mapping is a guess.
2. **Burn tickets** (`GetBurnTicketReq`): never captured; daisy-daemon answers `connectionError` / `ActivationFailed`
   without asking demux.
3. **`ownershipList`** (`secureDlcEnabled: true` games): UNO's exchange had none; we send none.
4. Warm cache: whether the launcher reuses the ownership token until its expiry (we fetch a fresh one per activation;
   game tokens are cached per `uplayId` + `requestToken` in `uplay_aux`).
5. Whether the launcher replies to `InvalidateCachedTokenReq` (we send an empty `ActivateRsp`), and what
   `InitRsp.uplayPID`/`addonsToValidate` it sends (a pipe capture would show it). The DLL imports
   `GetNamedPipeServerProcessId`, `OpenProcessToken`/`GetTokenInformation` and has a `WindowsSecureFileToken` class: it
   probably checks the pipe server against `uplayPID`, maybe the server binary too; a signature check would fail for
   daisy-daemon and is untested.

## Owned games (`ownership_service` `InitializeRsp`)
`captures/uno-denuvo.jsonl` L41 (≈139 KB): `OwnershipRsp.2 = InitializeRsp {1: 1, 2: OwnedGames, 3 {…}, 5: 0, 6: 0}`,
`OwnedGames {1: OwnedGame}` repeated (413 entries). UNO's entry:

```
1: 3352  2: ""  3: 0  5: 3352  6..12: 0/""  13: 3  16: [3765, 3766, 3776, …] (product associations / DLC)
17: <1963 bytes>  18: 0  19: 3352  20: 1  21: <40 hex chars>  22: ""  23: 0  24: ""  25: 21585
26 {1: 21585, 2: <11 chars>}  27: 3674  28: 656  29: 0  30: <uuid>  31: <uuid>  33, 36..39: 0  41 {1: <uuid>, 2..4: ""}
```

Field 17 is the product's configuration YAML: the sniffer labels any multi-line string `bytes`, so it shows as bytes.
Fields 30 and 31 are UUIDs, most likely the UbiServices space and app ids, but the sniffer redacts every UUID on the
demux stream, so the capture can't say which is which. daisy-daemon reads the app id from the YAML's `app_id:` line
first, and only falls back to field 31 (the community ownership schema's `ubiservices_app_id`). It logs both
candidates (`demux: game's UbiServices app id`, with `source`, `field30`, `field31`) so a live run can confirm. App and
space ids are public identifiers, not secrets. The list is decoded on its own, after the `InitializeRsp`, so a field we
mis-typed can only cost the app id, never the game ticket. Fields 1, 7, 8, 13, 17, 20, 30 and 31 are declared; every
captured entry uses the same wire types for them (varints for 7/8/13/20).

**What the fields mean (inferred, `library`).** A live list for the same account (413 entries, December 2026) was
matched against the capture by product id and read alongside each configuration YAML:

| Field | Values | Reading |
|---|---|---|
| 8 | `0` on all 7 products with a `start_game` section; `1` on DLC/ULC/add-ons (`is_ulc: yes`); `5`, `8`, `10`, `11` on the rest | product type (0 = game) |
| 20 | `1` on 58 entries, absent on 355; absent on a shut-down free-to-play game that still has `start_game` | owned |
| 7 | `3` on the Steam copies (Siege 1843, Watch_Dogs 2 3619, Siege test server 10424), `0` elsewhere | third-party activation (3 = Steam) |
| 13 | `3` on released games, `1` on the test servers (4865, 10424) | state |

Configurations name a game's Steam copy relationship: `root.third_party_platform.name: Steam`,
`root.start_game.steam.steam_app_id: 359550` and `root.override_uplayid: 635` (the Ubisoft edition). Names and
images may be localization keys (`name: l1` → `localizations.default.l1`); image values are file names on
`https://ubistatic3-a.akamaihd.net/orbit/uplay_launcher_3_0/assets/`.

`daisy-daemon library` (`crates/daisy-daemon/src/library.rs`) opens a fresh demux connection per stored account
(authenticate, open `ownership_service`, `InitializeReq`; `dmx::fetch_owned_games`), keeps products with
`start_game`, not `is_ulc`/`is_dlc`, field 8 = 0, field 20 = 1 and a name that isn't a test server / beta /
soundtrack, folds Steam copies into an owned Ubisoft edition, and merges the result with the registry's installs.
Unlike the game-ticket exchange, a list that doesn't decode is an error there.

`ProductRsp` (UNO sent three `ProductReq`s after `InitReq`) lists only the running product
(`ProductEntry::base_game(<product id>)`, 3352 for UNO, never Siege's id); its DLC (`OwnedGame.16`) isn't listed.

## Download manifests and `verify`
Schemas read from upc.exe build 13423 (`proto_download/download.proto`,
`proto_download_install_state/download_install_state.proto`); Rust in `crates/daisy-daemon/src/manifest.rs`.

**Container** (`<install>/uplay_install.manifest`, and the CDN's `manifests/<id>.manifest`):

```
u32 LE version = 1 | u32 LE signature_len | u32 LE payload_len | signature (base64, RSA-2048) | payload (zlib)
```

The lengths must add up to the file size exactly. The payload inflates to `mg.protocol.download.Manifest`. The
**manifest id** is the upper-case hex SHA1 of the *compressed* payload; `uplay_install.state` field 1
(`manifest_sha1`) holds it. UNO: `EBF2F9215AEBC10E0247A0BD1E12D00050DD1225` (322,700-byte file, 344-byte
signature, 322,344-byte payload, 3126 chunks/files, 5390 slices, 5,475,086,195 bytes on disk, 3,735,562,451 to
download, Zstd (`compressionMethod` 3), 2 MiB slices, no `slicerConfig`).

**Slices.** `File.slices[i]` is the SHA1 of the i-th *uncompressed* slice on disk (`Slice.downloadSha1` hashes the
compressed CDN blob instead). Sizes come from `File.sliceList[i].size`, offsets from `sliceList[i].fileOffset`
(content-defined slicing) or else back to back; with no `sliceList`, slices are `sliceSizeDeprecated` bytes, the
last one shorter.

**Paths.** `File.name` is backslash-separated and relative to the install directory. It comes from the network, so
daisy rejects `..`/`.`/empty components, rooted and UNC paths, anything with `:` (drive letters, NTFS streams), NUL
and control characters, `<>"|?*`, names ending in `.` or space, and device names (`CON`, `NUL.txt`, `COM1`, …).

**`daisy-daemon verify <product_id> [--dir <path>] [--json]`** (`verify.rs`) reads the manifest and state from the
install directory (registry `Installs\<id>\InstallDir` unless `--dir`), re-hashes every listed file's slices on up to
8 threads, and reports missing files, wrong types, size mismatches, corrupt slices (by index), unreadable files,
unsafe names and inconsistent slice layouts. Chunks the state marks not downloaded are skipped; files not in the
manifest are ignored. Read-only. Exit 0 = clean, 3 = problems, 1 = could not verify. On this machine (2026-12-06):
UNO 3352 clean, 3126/3126 files and 5390/5390 slices, the state names the same manifest.

## `download_service` and the CDN (captured + confirmed live)
Captured from upc.exe build 13423 (`captures/dl.jsonl` L63–L70), then checked live against the real service for UNO
(December 2026, read-only). Rust in `download_service.rs` (client), `cdn.rs` (HTTP + checks), `install.rs` /
`uninstall.rs`.

**Handshake**, all on one demux connection (u32-BE framed protobuf in `Push.DataMessage`, like every service):

| # | direction | service | message |
|---|---|---|---|
| L63/64 | ↑/↓ | `ownership_service` | `GetOwnershipToken 28 {1: product}` → `27 {1: 1, 2: <token, 957-char JWE>, 3: <expiry, unix s>}` |
| L65/66 | ↑/↓ | demux | `OpenConnectionReq "download_service"` → connection id |
| L67/68 | ↑/↓ | `download_service` | `Upstream {1: Req {1: 1, 2: InitializeReq {5: <ownership token>, 6: <network id>}}}` → `Downstream {1: Rsp {1: 1, 2: InitializeRsp {1: true}}}` |
| L69/70 | ↑/↓ | `download_service` | `Req {1: 2, 3: UrlReq {1: [{1: product, 2: [<relative path>, …]}]}}` → `Rsp {1: 2, 3: UrlRsp {1: [{2: [{1: [<url>, …]}, …]}], 2: 3600}}` |

- `InitializeReq` fields 1–4 (`product_id`, `branch_id`, `expiration`, `signature`: the older SignOwnership variant)
  are not sent. **`network_id` (6) is optional**: initializing with none, the UbiServices user id, profile id or
  session id all succeed. daisy sends the user id.
- Request ids count from 1 per `download_service` connection (`InitializeReq` = 1, then the `UrlReq`s).
- `GetOwnershipToken` names the owned product id. `UrlReq.product_id` (and the CDN path) is
  `OwnedGame.download_id` (field 5). The two are equal for UNO, and daisy keeps them apart.
- `UrlRsp`: one `UrlResponse` per `UrlReq.Request`. Its `download_urls` has **one entry per relative path, in
  order**, and each entry's `urls` is that path's mirror list (one mirror for every path asked for live). `result` is
  proto3 and omitted on success; `1` = not owned. `ttl_seconds` = 3600.
- **Batch size:** 20 paths per `UrlReq` always answered. One request for ~70 paths, sent first on a fresh
  connection, got no answer within 15 s. daisy keeps batches at 20.
- **The ownership token lasts ~15 minutes** (expiry = issue + 902 s). Before it runs out daisy asks
  `ownership_service` for a fresh token and sends a new `InitializeReq` on the same connection (2 minutes of margin).
  URLs are cached for `ttl_seconds` − 5 min. A 401/403/404/410 from the CDN invalidates that path's URL, which is
  asked for again (twice at most). A demux connection that drops or stops answering (timeout) is reopened once.

**CDN.** Plain `http://uplaypc-s-ubisoft.cdn.ubi.com/uplaypc/downloads/<download_id>/<relative path>?<signed query>`.
The query (~230 chars) is the authorization: it is never logged or printed. Relative paths:

- `manifests/<ID>.manifest` (also `.metadata` and `.licenses`): UNO's is 322,700 bytes, and SHA1(payload) = the
  id, as `OwnedGame.latest_manifest` (field 21) says.
- **Slices, manifest version 3:** `slices_v3/<c>/<HEX>`, where `HEX` = upper-case hex of `Slice.downloadSha1` and
  `c` = `"0123456789abcdefghijklmnopqrstuv"[downloadSha1[0] & 31]`. Confirmed on six slices whose first bytes give
  `n r 9 6 v 3`. Example: `slices_v3/n/37691B3C5E4F348977A774E00714C5A0008375B0` is UNO's
  `Executables\Exe\baselib.dll` slice 0 (190,173-byte blob → 418,840 bytes).
- Every blob is a **bare Zstd frame** (`28 b5 2f fd`) with SHA1(blob) = `downloadSha1` and size = `downloadSize`.
- Versions 2 and 1 (`slices_v2/<c>/<HEX>` and `slices/<HEX>` in upc.exe's strings) are **unconfirmed**. Without a
  `downloadSha1`, daisy names the blob by the slice SHA1.

**Checks on every slice** (`cdn::check_slice`): blob size against `downloadSize`, then SHA1 against
`downloadSha1`, then decompression (Zstd, zlib or raw deflate, per `compressionMethod`; Lzham is refused), bounded
to exactly `Slice.size` bytes. Last, SHA1 of the data against `File.slices[i]`. A blob that fails is fetched again,
3 rounds over the mirrors with backoff. Bodies are capped at `downloadSize` (32 MiB without one).

**`daisy-daemon install <id> [--dir <path>] [--account <a>] [--json]` / `update <id> …`** (`commands::install_game`):
1. sign in and open one demux session;
2. check the product is owned (`owned = 1`), not `locked_by_subscription`, and has a `latest_manifest`;
3. `update` stops here (`InstallFinished {up_to_date: true}`) when the state's `manifest_sha1` already is the latest
   manifest and no `downloading_sha1` is pending;
4. the same session becomes the `download_service` connection;
5. fetch the manifest and check its id;
6. install (`install.rs`):
   - **plan**: a file whose size matches and whose slices all hash right is left alone. Any other file is rebuilt in
     `uplay_download\<name>.part` from the first source with the right SHA1: a valid range of the `.part` from an
     interrupted run, the same range of the current file, any slice of the previously installed manifest's files
     (moved or renamed data), else the CDN;
   - **download**: at most 8 blobs in flight, written into every `.part` that needs them;
   - **finalize**: fsync and rename each `.part` over its file, delete files only the old manifest lists, write
     `uplay_install.manifest` (the CDN container byte for byte) and `uplay_install.state`, remove `uplay_download`.

   At the start, `downloading_sha1` = target id is written into the state, so an interrupted run is recognisable and
   resumes. A directory whose state names another product (`uplay_id`) is refused (`WrongProduct`), so its files are
   never treated as obsolete. A URL answer shorter than the batch, or a file with missing slices at finalize, fails
   the install: no zero-filled `.part` is ever renamed into place.

   Directory: `--dir`, else the registered `InstallDir`, else `%LOCALAPPDATA%\daisy\games\<id>`. For `update` and
   `uninstall` that last one counts only if it holds a `uplay_install.state`, so installs made without admin rights
   (no registry entry) are still found.
   `install` over a complete install re-checks it and repairs it. Only chunks that are required and either
   language-neutral or in the chosen language (`en-US`) are installed, plus optional chunks in that language.

**`uplay_install.state` as daisy writes it** (fields match UNO's real one):
- `manifest_sha1`, `version` = 4, `selected_language`;
- `chunks` (`chunk_id`, `is_required`, `is_downloaded`, `language`, `uplay_id`, `tags`, `uplay_ids`);
- `languages` (from the manifest), `installed_languages`, `game_name`, `readme_files` / `manual_files`,
  `game_version`, `uplay_id`, `patch_required` = false;
- `install_date` (Windows FILETIME, kept across updates).

Licences, installers, shortcuts and registry entries already in an old state are kept as they are. daisy doesn't
accept licences, run `installRuns` (DirectX…), write `installRegistry` values or firewall rules. It warns, and the
Ubisoft launcher does them the next time it sees the game.

**Registry** (`launcher_registry.rs`, behind the `LauncherRegistry` trait; tests use an in-memory one). HKLM, 32-bit
view, as upc.exe writes them (read from UNO's):
- `SOFTWARE\Ubisoft\Launcher\Installs\<id>`: `InstallDir` = `C:/…/UNO/` (forward slashes, trailing slash), and
  `Language`;
- `…\Uninstall\Uplay Install <id>`:
  - `DisplayName`, `InstallLocation` (same form), `UninstallString`;
  - `Publisher` = Ubisoft, `HelpLink`, `URLInfoAbout`, `DisplayVersion`, `NoModify` = 1, `NoRepair` = 1;
  - upc.exe writes `UninstallString` as `"…\upc.exe" uplay://uninstall/<id>`; daisy writes
    `"<daisy-daemon.exe>" uninstall <id>`.

  Writing HKLM needs elevation: a refusal is a warning (`Warning` event), not a failure.

**`daisy-daemon uninstall <id> [--dir <path>] [--json]`** deletes exactly the files `uplay_install.manifest` lists:
- an unsafe name, or a path through a symlink or junction (any reparse point below the install directory), is skipped
  and reported;
- directories go only once empty, deepest first, so saves and configs the manifest doesn't list stay (`kept_files`),
  and so does the install directory unless it ends up empty;
- `uplay_download`, the manifest and state, and the registry keys are removed;
- so are the `.url` shortcuts the state names, on the desktops and in the Start menu, but only those whose content
  launches `uplay://launch/<id>/`;
- if a listed file can't be deleted (in use), the manifest, state, shortcuts and registry entries all stay, and the
  command fails, so `uninstall` can simply be run again once the game is closed;
- a directory whose state names another product is refused.

**`--json` events** (NDJSON on stdout, ASCII-only, one object per line, `type` tag; `events.rs`):
- `InstallStarted {product_id, manifest, install_dir, bytes_total, download_total, files_total, update}`;
- `Phase {product_id, phase}`, where `phase` is one of `ownership`, `manifest`, `planning`, `downloading`,
  `finalizing`, `post_install`, `uninstalling` or `done`;
- `Progress {product_id, downloaded, download_total, written, bytes_total, files_done, files_total, bps}`, at most
  4 per second;
- `FileFailed {product_id, path, error}` and `Warning {product_id, message}`;
- `InstallFinished {product_id, ok, manifest?, install_dir?, up_to_date?, downloaded, error?: {kind, message}}`;
- `UninstallFinished {product_id, ok, removed_files, kept_files, error?}`.

`error.kind` is one of `NotOwned`, `NotInstalled`, `Auth`, `Network`, `Disk`, `Integrity`, `Manifest`,
`UnsafePath`, `Unsupported` or `WrongProduct`. Exit code: 0 on success, 1 on failure, 2 on bad arguments.

**Live check (2026-12-06, read-only for UNO's install):** through `download_service` and `cdn.rs`, UNO's manifest
(id matches), `baselib.dll` slice 0 (all checks pass), and a partial `install::install` of `UNO_Data\app.info`
(14 bytes) into a temporary directory, whose hashes match the manifest.

## Zero-Connect runtime (`daisy-daemon setup`)

The goal is to play without Ubisoft Connect installed. `%ProgramFiles%\Daisy\runtime\` holds `upc.exe` (= daisy-daemon)
and only the genuine runtime files games load, and the launcher's `InstallDir` points there. The code is in
`crates/daisy-daemon/src/runtime.rs`. Everything below was checked read-only against launcher build 13423 (2026-12-06).

### Where the runtime lives, and why there
`HKLM\…\InstallDir` is machine-wide. Every game, including elevated ones and their anti-cheat, loads
`<InstallDir>\uplay_r264.dll` and starts `<InstallDir>\upc.exe`. A user-writable folder there (such as
`%LOCALAPPDATA%`) would let any unelevated program swap those files and get code run elevated. It also breaks when
setup is run with someone else's admin account (UAC over-the-shoulder), whose `%LOCALAPPDATA%` is a different one.

- The default is therefore **`%ProgramFiles%\Daisy\runtime\`**: 64-bit Program Files via `ProgramW6432`, even from a
  32-bit build. Its inherited ACL gives Administrators, SYSTEM and TrustedInstaller write access and Users read +
  execute, with no ACL code in Daisy.
- **The backup is next to it**, at `%ProgramFiles%\Daisy\runtime-backup.json`. A non-admin can't plant the value
  `--restore` writes back, and `--status`/`--restore` find it from any token.
- `DAISY_RUNTIME_ROOT` overrides `%ProgramFiles%\Daisy` (for development).
- **`--dir`** is still accepted.
  - A folder inside `%USERPROFILE%`, `%LOCALAPPDATA%`, `%APPDATA%`, `%TEMP%` or Daisy's data directory gets a warning.
  - The Ubisoft Connect folder (or any folder inside it) and a folder holding another program's `upc.exe` are refused
    (see below).
- Saves never go into the runtime folder; see [Running from the runtime folder](#running-from-the-runtime-folder).

### How games find the runtime (`upc_r2_loader64.dll`)
`upc_r2_loader64.dll` (games ship it; UNO has it in `UNO_Data\Plugins\x86_64\`) was disassembled. It runs:
1. `RegOpenKeyExW(HKEY_LOCAL_MACHINE, "SOFTWARE\Ubisoft\Launcher", 0, KEY_READ | KEY_WOW64_32KEY /* 0x20219 */)`.
   The key is `SOFTWARE\Ubisoft\LauncherCN` in WeGame mode (`-upc_wegame_mode`).
2. `RegQueryValueExW("InstallDir")`, which must be a REG_SZ.
3. It appends `uplay_r264.dll`, checks the file with `GetFileAttributesW`, then calls `LoadLibraryW(<full path>)`.

`HKEY_LOCAL_MACHINE` (0x80000002) is the only root it references. There is **no HKCU lookup and no fallback**, so
switching `InstallDir` needs an elevated process. The key is `HKLM\SOFTWARE\WOW6432Node\Ubisoft\Launcher` in the
64-bit view. When the value is missing, the loader has nothing to load and `UPC_Init` fails.

### The minimal runtime file set
PE imports (normal + delay-load):
- `uplay_r1/r164/r2/r264.dll`, `uplay_aux_r1/r164.dll` and `ubiorbitapi_r2/r264.dll` import only `KERNEL32`, `USER32`,
  `ADVAPI32` and `SHELL32`.
- `UbisoftGameLauncher.exe` also imports `discord-rpc.x86.dll` and `steam_api.dll`.
- `UbisoftGameLauncher64.exe` also imports `discord-rpc.x64.dll` and `steam_api64.dll`.

There is no MSVC runtime, libcrypto or Qt among the imports; everything is linked statically. The runtime is therefore:

| File | Signer | Why |
|---|---|---|
| `uplay_r264.dll` / `uplay_r2.dll` | Ubisoft | UPC API r2 (loaded by `upc_r2_loader[64].dll`) |
| `uplay_r164.dll` / `uplay_r1.dll` | Ubisoft | Uplay API r1 (`uplay_r1_loader[64].dll`) |
| `uplay_aux_r164.dll` / `uplay_aux_r1.dll` | Ubisoft | Denuvo activation helper (`uplay_aux_ipc_pipe_`) |
| `ubiorbitapi_r264.dll` / `ubiorbitapi_r2.dll` | Ubisoft | Orbit API (older titles' cloud saves) |
| `UbisoftGameLauncher.exe` / `UbisoftGameLauncher64.exe` | Ubisoft | game starter (`game_start` pipe) |
| `overlay64.dll` / `overlay.dll` | Ubisoft | in-game overlay renderer the SDK loads; `daisy-app` draws into it ([In-game surface](#in-game-surface-uplay_overlay_ipc_pipe_)) |
| `discord-rpc.x86.dll` / `discord-rpc.x64.dll` | Ubisoft | imported by the game starters |
| `steam_api.dll` / `steam_api64.dll` | Valve Corp. | imported by the game starters |
| `version.txt` | (data) | launcher build, e.g. `13423` |

That is about 26 MB, against hundreds of MB for Ubisoft Connect. Left out:
- `upc.exe` (ours replaces it);
- `UplayWebCore.exe`, `libcef.dll`, `chrome_elf.dll`, the `.pak` files and `locales\` (Chromium, which also draws
  Ubisoft's own overlay UI: Daisy's is `daisy-app`);
- `UplayService.exe`, `UpcElevationService.exe`, `UplayCrashReporter.exe` and `UbisoftExtension.exe`;
- the GL/Vulkan DLLs, `data\`, `shareplay\`, and the installer/uninstaller.

Every PE needs a valid Authenticode signature from its signer above. The check uses `WinVerifyTrust` with no UI and no
network revocation fetches, then reads the leaf certificate's simple display name.

### Where the files come from
- **`--source local`:** the files are copied from the Ubisoft Connect folder (the backup's original `InstallDir`, else
  the current one). Ubisoft Connect is only read. Each copy is checked against the source's size and SHA1, then for its
  signature.
- **`--source cdn`:** the files come from Ubisoft's **official installer on its own CDN**,
  `https://static3.cdn.ubi.com/orbit/launcher_installer/UbisoftConnectInstaller.exe` (263 MB). They are fetched file by
  file with HTTP range requests (about 1 MiB of header, then each file's block), so Daisy never redistributes Ubisoft
  binaries.
- **`--source auto`** (the default): local if every file is there, else cdn. A runtime that is already complete and
  verified is kept as is (nothing is downloaded); an explicit `--source` always restages.

**Why not the client-patch channel?** demux's `GetPatchInfo` works before authentication. Request:
`Req{1: 0, 5: {1: "175.2", 2: 0}}`. Answer: `{1: 1, 2: "175.2", 4: "https://static3.cdn.ubi.com/orbit/releases/175.2/patches/",
5: 13423}`. But every file name tried under that base (`13423`, `13416_13423.zip`, `version.txt`, `manifest.json`,
…) answers 404. The launcher's log doesn't name the patch file, and `upc.exe` is packed. The patch format is therefore
unknown, while the installer is public, stable and current (same build, 13423).

### The installer format (NSIS 3, Unicode, non-solid zlib)
1. **`firstheader`** is 512-byte aligned (at 243 712 in the current build):
   - `u32 flags` (0);
   - `EF BE AD DE "NullsoftInst"`;
   - `u32 header_len` (1 573 008, inflated);
   - `u32 total_len` (from `firstheader` to the end of the data, 262 915 707).
2. **Header block** at `firstheader + 28`: a `u32` length word, then the block. Bit 31 of the word means compressed
   (raw deflate), and the rest is the stored size (0x5463a).
3. The inflated header starts with `u32 flags` and 8 × `(u32 offset, u32 count)` blocks:
   - pages, sections, **entries** (28-byte entries: opcode + 6 `i32` parameters);
   - **strings** (UTF-16; codes 1–4 take one `u16` parameter, and code 3 is a variable, number =
     `(lo & 0x7F) | (hi & 0x7F) << 7`);
   - langtables, ctlcolors, bgfont, data.
4. **Entries:**
   - `EW_CREATEDIR` (11) with parameter 1 = 1 is `SetOutPath`. The root is `$INSTDIR` (var 21) or `$_OUTDIR` (31,
     used by `File /r`); `$_OUTDIR\data`, `$_OUTDIR\shareplay`, … are subfolders.
   - `EW_EXTRACTFILE` (20) is `[overwrite, name, data offset, filetime lo, filetime hi, allow-ignore]`.
   - Daisy takes only files extracted while the out-path is the root. A `version.txt` or loader in a subfolder doesn't
     count, and `$PLUGINSDIR\*.dll` installer plugins never do.
5. **Data block** = header block end (589 402). Each file is its own block at `data start + offset`: a length word as
   above, then the raw-deflate stream.
6. A file is accepted only if:
   - its stream inflates to exactly its end (no truncation, no trailing bytes, ≤ 64 MiB);
   - it is a PE (`MZ`), or `version.txt` is digits;
   - it passes the signature check.

   Range answers are checked against `Content-Range`. A server that ignores `Range` (200) is refused rather than read
   to the end. The HTTP client is HTTPS-only, redirects included, so a redirect to `http://` fails instead of
   downgrading. There is no per-file hash in NSIS; integrity comes from TLS, the exact deflate end and Authenticode.

The current build has 48 root files. Nothing about the layout is hard-coded beyond the format: a renamed or missing
runtime file is reported as `installer_format`.

### The registry switch, and undoing it
- **`setup`:**
  1. **Refuse, before touching anything** (`would_clobber`):
     - a runtime folder that is the Ubisoft Connect folder or inside it (that folder is the backup's original
       `InstallDir`, else the current one). Containment is checked case-insensitively and with `/` = `\`, and again
       through the real paths (`..`, short names, links);
     - a folder that already holds a `upc.exe` that isn't Daisy's: no `daisy-runtime.json`, and not byte-for-byte this
       daisy-daemon. Ubisoft Connect's `upc.exe` is never overwritten.
  2. **Fail fast without elevation** (`needs_elevation`): open the launcher key for writing (`KEY_SET_VALUE |
     KEY_CREATE_SUB_KEY`, 32-bit view; while the key doesn't exist, its nearest existing parent) without writing
     anything, then create the runtime folder under Program Files. An unelevated run stops here: nothing downloaded,
     no folder created, no backup.
  3. Stage the files (`<name>.part`, verify, rename) and `daisy-runtime.json` (source, origin, build, and each file's
     size, SHA1 and signer), and copy daisy-daemon in as `upc.exe`.
  4. **Unless it already exists**, write `%ProgramFiles%\Daisy\runtime-backup.json`
     (`{key, value, original, runtime_install_dir, created_unix}`; `original: null` means there was no value). It is
     created with `create_new`, so a later run never replaces it, even if something else rewrote `InstallDir` in
     between (that case is reported as a warning).
  5. Write `InstallDir` = the runtime folder, in the launcher's own form (forward slashes, trailing slash).
- **`setup --restore`** writes back the backup's original (or deletes the value if there was none), then deletes the
  backup.
  - If `InstallDir` is neither the runtime nor the original any more, it is left alone and the backup is kept.
  - The runtime folder isn't touched.
- **`setup --status`** is read-only. It re-hashes the files against `daisy-runtime.json`, then shows `InstallDir`,
  whether games use the runtime, and what `--restore` would put back. `--json` prints one object on every action
  (`{"ok": false, "error": {kind, message}}` on failure).

### Running from the runtime folder
- `UbisoftGameLauncher.exe` is found next to `upc.exe` (the first place `run` and launcher mode look).
- **Saves:**
  - if the original Ubisoft Connect folder (from the backup) has a `savegames\` folder, it keeps being used, so progress
    carries over;
  - otherwise they go to the player's own `%LOCALAPPDATA%\daisy\savegames\`, for both `run` and launcher mode. Games
    never write into the admin-only runtime folder.
- The runtime folder is recognised by its `daisy-runtime.json`.

## Needs dmx?
- Ticket (`InitRsp.8`): UbiServices session from the Steam ticket — **no dmx**.
- Account info (`InitRsp.2`): UbiServices profile — **no dmx**.
- Owned products (`InitRsp.5`, `ProductRsp`) and CD keys (`InitRsp.6`): come from the launcher's **ownership** service (dmx) in the real client. **Open question:** does Siege work if these list only 1843 (or a cached list), with no CD keys?
- Avatars: public Ubisoft avatar CDN by profile id (confirmed, see [Avatars](#avatars)), so **no dmx**.
- Store catalogue: could be an empty list if Siege accepts it (Steam copies buy through Steam anyway) — **open question**.
- Denuvo game tokens (`uplay_aux_ipc_pipe_`): `ownership_service` `GetOwnershipToken` + `denuvo_service` — **dmx needed**
  for Denuvo games (implemented), see [Denuvo](#denuvo-uplay_aux_ipc_pipe_). Burn tickets: uncaptured.

## Open questions (for phase 2)
1. Exact UbiServices call to turn the Steam ticket(s) from the handshake into a session — endpoint and `steam t=` scheme now known to be parsed; the game's app id (not Connect's) and which of `22.2`/`22.7`/`22.9` succeeds still to confirm live (see above).
2. Does Siege accept a minimal owned-products list / no CD keys / empty store?
3. What request `8.3 {2: 6}` is (not the overlay: that is `9`, see [Overlay](#overlay-uplay_ipc)).
4. What `InitRsp.9` is.
5. Whether `TicketPush` (ticket refresh) is sent during long sessions — capture was ~1 minute.
6. ~~Avatar pixel format and size layout~~ — answered: BGRA, no size fields (see [Avatars](#avatars)). Sizes `1`/`3` unseen.
7. Whether any of the unused pipes must exist for Siege or `UbisoftGameLauncher` to proceed (`uplay_aux_ipc_pipe_` must, for
   Denuvo games: now served).
