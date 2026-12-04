# upc.exe ↔ Siege pipe protocol — notes from capture `siege-1` (2026-12-03)

Source: Frida sniffer on `upc.exe` (launcher build 13423), Siege launched from Steam, main menu + friends list, quit.
Raw capture is local-only (`captures/`, git-ignored) — it contains the account's email, UbiServices ticket and CD keys.
Field numbers below are from schema-less decoding; message names are **likely** matches from `protocol-names.txt`, not confirmed.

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
| `uplay_overlay_ipc_pipe_` | `overlay64.dll` (Ubisoft's, loaded in the game) | Optional — in-game overlay POC, see [In-game overlay](#in-game-overlay-uplay_overlay_ipc_pipe_) |
| `uplay_service_ipc_pipe_` | `UplayService.exe` (updater) | No |
| `upc_api_process_ipc_pipe_standard`, `uplay_aux_…`, `orbit_…`, `uplay_protocol_…`, `crash_reporter_…` | none seen | Create them anyway in case of probes? (open question) |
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
- `2` account: Ubisoft profile id, display name, username, **email**, another name, country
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
- **InitRsp.2** account strings: `1` profile id (UUID; same as the user id the launcher logs), `2`, `3`, `5` three different names
  (which is display name vs. username is a guess), `4` email, `6` two-letter country.
- Request ids are `n << 16` for the first request of a kind and then count up (`65536, 65537, …`).

## UbiServices Steam sign-in (for daisy-daemon)
Source: the real `upc.exe` captured with `tools/sniffer/sniff_http.py` (redacted shape only: no ticket or account values
were recorded). `upc.exe` is packed (`.ubx*` sections; its import table only shows `Secur32!DecryptMessage`,
`WINHTTP!WinHttpCloseHandle` and the like), so the sniffer hooks Schannel (`sspicli!EncryptMessage`/`DecryptMessage`) plus
the WinHTTP request APIs, attaches only to `upc.exe`, and records each UbiServices exchange as: method, path (non-public ids
replaced by `<uuid>`), header names, values of non-secret headers, the `Authorization` scheme with the first 12 characters
and length of the credential, JSON body keys, and the response status, error message and JSON shape.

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
- **Dead ends (live runs before the capture):** `22.9`/`22.7`/`22.2.5` under Connect's id → `401 Steam ticket is invalid`;
  the same under Siege's id `e3d5ea9e-50bd-43b7-88bf-39794f4e3d40` → `403 The operation is not allowed`.
- **Siege's own ticket:** the game's `InitRsp.8` is a different, ≈684-character JWE (`{"enc":"A128CBC","int":"HS256",
  "typ":"JWE",…}`), not the ≈3.5k-character launcher ticket. It comes from demux (see below), and daisy-daemon fetches it
  there after sign-in (`dmx.rs`); if that fails, the game gets the launcher ticket instead.
  The real launcher also hands the game Siege's app id `e3d5ea9e-50bd-43b7-88bf-39794f4e3d40` as `InitRsp.22 {1: <id>}`;
  daisy-daemon sends it too. The rest of `InitRsp.11`–`23` in `siege-1`: `11 {1: 0}`, `12: 0`, `14 {1: 0}`,
  `15 {1: 1, 2: 3}`, `16 {1: int, 2: int, 3: 1065353216 (= 1.0f)}`, `17 {1: <savegame dir>}`,
  `18 {1: repeated UUIDs, 2: 1}`, `19 {1: 1, 2: 0}`, `20 {2: 1}`, `21 {1: repeated UUIDs, 2: 1}`, `22 {1: app id}`,
  `23` empty. Meanings are unknown except 17 and 22.
- **`InitRsp.17` (savegame directory):** a nested message `{1: string}` (107 bytes captured: `0a 69` + 105 characters),
  not a plain string: `C:/Program Files (x86)/Ubisoft/Ubisoft Game Launcher/savegames/<Account.1>/1843/`. That is
  the launcher's install directory with forward slashes, `savegames/`, the same UUID as `InitRsp.2.1` (the profile
  id), the product id, and a trailing slash. daisy-daemon sends `<its own directory>/savegames/<profile id>/<product>/`
  (it sits at `upc.exe`'s path, so that is the same directory; `DAISY_LAUNCHER_DIR` overrides it). It creates the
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
  space `parameters`, 11–15 KB responses); an agent that forwarded those responses slowed it enough to lose the race.
  `http_agent.js` therefore scans natively, forwards only request heads, follows responses for non-GET requests only,
  and stops observing module loads once hooked. It also reports every place a game-ticket JWE (`{"enc":"A128CBC"…`)
  appears in any decrypted TLS stream (with the TLS server name and the field holding it), to find where `InitRsp.8`
  comes from.
- **`InitRsp.8` comes from demux.** The third capture saw the 684-character game ticket in a 712-byte response from
  `dmx.upc.ubisoft.com`, as protobuf field `2` (length 684) at offset 28. To get the exchange that produces it,
  `sniff_http.py` now also records the demux stream (on by default; `--no-dmx` turns it off). Records on TLS
  connections whose Schannel server name is `dmx.upc.ubisoft.com` are forwarded both ways (≤ 64 KB per record,
  ≤ 4 MB per connection and direction) and rebuilt into u32-BE length-prefixed frames. Each frame is decoded
  schema-less. Only small integers, lowercase service/method names and version numbers are kept as they are.
  Everything else becomes a description: tickets (`<jwe len=N>`), UUIDs, emails, CD keys, hex ids, other strings,
  binary blobs and 64-bit integers.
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

## In-game overlay (`uplay_overlay_ipc_pipe_`)
Package `mg.protocol.overlay`; schema from the descriptor embedded in `overlay64.dll` (`proto_overlay/overlay.proto`).
Types: `crates/daisy-daemon/src/overlay_proto.rs` (the subset we use). Same framing as every pipe. The DLL connects
**once**, early, and doesn't retry, so daisy-daemon creates this pipe before the game pipes (best effort: if it can't,
the game still launches). Several connections may be open at once (one per game process).

- **DLL → us: `Upstream {1: Req}`.** `Req.1 StartReq {width, height, pid}`, `.2 ResizeReq {width, height}`,
  `.3 Win32KeyMessageReq {message, w_param, l_param}` (raw `WM_*`), `.5`/`.6 MouseButtonPressed/ReleasedReq {button}`,
  `.7 MouseMovedReq {x, y, modifiers?, is_virtual?}`, `.8 MouseWheelMovedReq {scroll_x, scroll_y}`, `.10 CloseUiReq`,
  `.15 BufferReadyReq`, `.21 UpdateFpsReq {fps}`, `.22 FocusEventReq {focus?}`. Others exist (IME, streaming,
  screenshots, `.12 GetConfigurationReq`) and are only logged.
- **Us → DLL: `Downstream {1: Push, 2: Rsp}`.** `Rsp.1 StartRsp {1: StartSuccessRsp | 2: failure}` where
  `StartSuccessRsp = {1: shared_memory_name, 2: shared_memory_mutex_name, 3: product_id, 4?: ubiservices_application_id,
  5?: ubiservices_space_id, 6?: virtual_controls_enabled}`; `Rsp.2 ResizeRsp {1: {1: name, 2: mutex name} | 2: failure}`;
  `Rsp.3 ViewUpdatedRsp {1: [Rectangle {top_left_posX, top_left_posY, bottom_right_posX, bottom_right_posY}], 2: version}`.
  `Push.3 CursorChangePush {cursor_id}` (Win32 `IDC_*`, `32512` = arrow), `Push.5 UiOpenedPush {success}`,
  `Push.6 UiClosedPush {success}`.
- **Surface:** a named pagefile-backed file mapping of `width * height * 4` bytes, BGRA with premultiplied alpha, plus a
  named mutex held while either side touches the pixels. Names carry no `Local\`/`Global\` prefix (session namespace,
  as the real launcher's). Each `ViewUpdatedRsp` must be acknowledged by `BufferReadyReq` before the next.

**daisy-daemon (POC, `overlay.rs`):** on `StartReq` it creates `daisy_overlay_view_<pid>_<seq>` /
`daisy_overlay_mutex_<pid>_<seq>` (zeroed = transparent), answers `StartSuccessRsp` (`product_id`, the game's UbiServices
app id, `virtual_controls_enabled = false`, no space id) and pushes `CursorChangePush {32512}`. `ResizeReq` moves to a
new surface and answers `ResizeSuccessRsp`. **Open** — the game's `IpcReq.9` (sent to the overlay connection of the
asking pid, else every started one) or `Shift+F2`: lock, draw a centred 520×260 test card (charcoal
`rgba(18,20,26,0.85)`, 2 px `#FFD23F` border, red/green/blue squares top-left), unlock, `ViewUpdatedRsp` (full frame,
`version + 1`), `UiOpenedPush`, then `OverlayStateChangedPush(2)` on `uplay_ipc`. **Close** — `Esc`, right click
(`button 1`), `CloseUiReq` or `Shift+F2`: clear the surface, `UiClosedPush`, `OverlayStateChangedPush(3)`, then
`ViewUpdatedRsp`. An update made while the previous one is unacknowledged waits for `BufferReadyReq` (several coalesce
into one). If the DLL disconnects while open, `3` is pushed so the game gets its cursor back. Key and button messages
are logged at `info`; mouse moves and FPS at `trace`.

Unconfirmed: the dirty rectangle's bottom-right is sent exclusive (`width, height`); whether the DLL forwards keys while
the overlay is closed (for `Shift+F2` to open it) is what the `info` key log is there to find out.

## Daisy control pipe
`\\.\pipe\terminal_<session>_daisy_control` (`daisy_ipc::control_pipe_name`), served by daisy-daemon for `daisy-app`.
Not a Ubisoft pipe. Newline-delimited JSON, one object per line, tagged by `"type"`; types live in `crates/daisy-ipc`.
No tickets, emails, CD keys or other secrets cross it. It is optional: if daisy-daemon can't create it (the name is
taken) or its accept loop fails, that is logged and the game pipes keep running without it.

- **Daemon → app (`DaemonEvent`):**
  - `Snapshot {session, active_game_pids, product_id, overlay_open}`: first line on every connection, and the answer
    to `RequestSnapshot` (also sent if the client falls behind, see below). `session` is
    `{profile_id, display_name, username}` or `null` before sign-in.
  - `OverlayShowRequested {section, game_pid}`: the game sent `IpcReq.9`. `game_pid` is `null` if that connection had
    not sent `InitReq`.
  - `SessionUpdated {session}`: UbiServices sign-in succeeded.
  - `GamePidsUpdated {active_game_pids}`: the pids of `uplay_ipc` connections that sent `InitReq` changed (sorted).
  - `OverlayStateChanged {open}`: the overlay state changed, by a `SetOverlayOpen` or by the daemon's own close when
    the last client left. Not sent when a command changes nothing.
- **App → daemon (`UiCommand`):** `SetOverlayOpen {open}` (push `2`/`3` to the game) and `RequestSnapshot`. Lines that
  don't parse are logged (length only) and ignored; invalid UTF-8 is replaced, and lines over 64 KiB are dropped
  unbuffered. None of these disconnects the client.
- A client that falls behind (more than 64 queued events) loses the queued events and gets a fresh `Snapshot` instead.

Example: `{"type":"OverlayShowRequested","section":1,"game_pid":7084}` ← daemon; `{"type":"SetOverlayOpen","open":true}` → daemon.

## Needs dmx?
- Ticket (`InitRsp.8`): UbiServices session from the Steam ticket — **no dmx**.
- Account info (`InitRsp.2`): UbiServices profile — **no dmx**.
- Owned products (`InitRsp.5`, `ProductRsp`) and CD keys (`InitRsp.6`): come from the launcher's **ownership** service (dmx) in the real client. **Open question:** does Siege work if these list only 1843 (or a cached list), with no CD keys?
- Avatars: public Ubisoft avatar CDN by profile id (confirmed, see [Avatars](#avatars)), so **no dmx**.
- Store catalogue: could be an empty list if Siege accepts it (Steam copies buy through Steam anyway) — **open question**.

## Open questions (for phase 2)
1. Exact UbiServices call to turn the Steam ticket(s) from the handshake into a session — endpoint and `steam t=` scheme now known to be parsed; the game's app id (not Connect's) and which of `22.2`/`22.7`/`22.9` succeeds still to confirm live (see above).
2. Does Siege accept a minimal owned-products list / no CD keys / empty store?
3. What request `8.3 {2: 6}` is (not the overlay: that is `9`, see [Overlay](#overlay-uplay_ipc)).
4. What `InitRsp.9` is.
5. Whether `TicketPush` (ticket refresh) is sent during long sessions — capture was ~1 minute.
6. ~~Avatar pixel format and size layout~~ — answered: BGRA, no size fields (see [Avatars](#avatars)). Sizes `1`/`3` unseen.
7. Whether any of the unused pipes must exist for Siege or `UbisoftGameLauncher` to proceed.

## Sniffer blind spots
The sniffer sees `ReadFile`/`WriteFile` and completions via `GetOverlappedResult(Ex)` / `GetQueuedCompletionStatus(Ex)`.
It does **not** see `ReadFileEx` (APC completion) or threadpool I/O completed through `NtRemoveIoCompletion`.
The Ubisoft pipes captured fine, but a pipe that shows only `out` traffic may be one of those cases.
