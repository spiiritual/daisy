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

| Pipe | Client | Needed by upc-lite? |
|---|---|---|
| `game_start_ipc_pipe_` | `UbisoftGameLauncher.exe` | **Yes** — start handshake |
| `uplay_api_process_ipc_pipe_` | each Siege stage (3 connections) | **Yes** — process registration |
| `uplay_ipc_pipe_` | each Siege stage (3 connections) | **Yes** — the game API |
| `uplay_overlay_ipc_pipe_` | overlay DLL injected in the game | No — we don't inject an overlay |
| `uplay_service_ipc_pipe_` | `UplayService.exe` (updater) | No |
| `upc_api_process_ipc_pipe_standard`, `uplay_aux_…`, `orbit_…`, `uplay_protocol_…`, `crash_reporter_…` | none seen | Create them anyway in case of probes? (open question) |
| `mojo.*` | Chromium internals | No |

## Handshake (`game_start` pipe)
1. **In** (≈1 KB), `1.1`: launcher build (`13423`), product id (`1843`), `4: 1`, game exe path, game args (`-uplay_steam_mode`), a 64-bit value, `17: 2`, and **`22` = Steam block**:
   SteamID (as string, twice), app id `359550`, an auth-ticket-like blob (`22.2`: ids + 128-byte hex), `22.7` = id + 128-char base64 ticket, `22.9` = 480-char hex Steam session ticket, `22.12` = hex-encoded game dir.
   → **upc gets the Steam tickets handed to it.** upc-lite doesn't need to call `steam_api64.dll` itself.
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
upc-lite treats any open `uplay_api_process` or `uplay_ipc` connection as "game present" and exits only after 60 s with none.

## Game API (`uplay_ipc` pipe) — per connection, in order
| # | Request (field) | Reply (field) | Likely names | Notes |
|---|---|---|---|---|
| 1 | `1` init: product, pid, api ver, nine `1` flags (subsystems) | `1` (≈2 KB) | InitReq / InitRsp | **See below — the important one** |
| 2 | `23 {1 {1: reqid}}` (×3 / ×2) | `15` (≈670 B) | ProductReq / ProductRsp (`GetProductListReq`) | List of owned products/DLC: `{1: product id, 2: 2, 3: 1, 4: 3, 6: 1}` each |
| 3 | `10 {1 {1: reqid, 2: profile id, 3: 2}}` (×13) | `7` (≈65.5 KB each) | AvatarReq / AvatarRsp | Avatars for 13 profiles (the friends list). 65.5 KB ≈ 128×128 RGBA raw |
| 4 | `8 {3 {1: reqid, 2: 6}}` | `5 {3 {1: reqid, 2: 1}}` | OverlayReq/Rsp? | Unknown; small |
| 5 | `20 {1 {1: reqid}}` | `14 {1 {…}}` (≈14 KB) | StoreReq / StoreRsp (`GetStoreProductsReq`) | In-game store catalogue (R6 Credits packs, prices, image URLs) |
| – | — | `14 {2: empty}` | Store push? | Unprompted, empty |

### InitRsp (`1`) contents
- `1: 1` (result ok)
- `2` account: Ubisoft profile id, display name, username, **email**, another name, country
- `3: 1`, `4: 1843`
- `5`: repeated owned product ids (≈27)
- `6`: repeated `{product id, CD key}` (keys for DLC products; empty for 1843)
- `7: 0`
- `8`: **UbiServices ticket** (≈684 chars, JWE-style, `{"enc":"A128CBC","environment":"prod",…}`) — what the game uses to talk to Ubisoft directly
- `9`: repeated `{id, 0}` (≈12 entries, ids 2241…; unknown — achievements? subscriptions?)

## Exact layouts (re-checked against `siege-1` for upc-lite)
Encoding is proto2-style: the launcher writes zero-valued fields explicitly (e.g. step `{3: 0, 4: 0, 5: 0}`, `InitRsp.7: 0`),
and repeated scalars are **unpacked** (`InitRsp.5` is one tag per product id). `crates/upc-lite/src/proto.rs` reproduces the
captured bytes exactly for every reply below.

- **game_start in** `1 {1 {…}}`: `1` build (varint), `2` product, `4: 1`, `10` exe (string), `11` args (string), `12` u64, `17: 2`,
  `22` Steam block, `23` empty bytes. Steam block: `1` SteamID (string), `2 {1: 2, 2: int, 3: 0, 4: 84, 5: 128 raw bytes}`,
  `3` SteamID again, `4` app id (`359550`), `7 {1: int, 2: 128-char base64 string}`, `9` hex string (480 chars ⇒ a 240-byte
  Steam auth session ticket), `11: 1`, `12` game dir (raw bytes), `13: 0`.
- **game_start out**: progress is four levels deep — `1 {5 {1 {1 {step}}}}` (18 bytes); result `2 {1 {1: 1, 2: 0, 8: 3, 9 {1 {step}, 1 {step}}}}`
  (36 bytes), steps listed in the order `{1,113}`, `{3,123}`. A step is `{1, 2, 3, 4, 5}` all always written.
- **ProductRsp** `15 {1 {1: req_id, 2: 1, 3: [entries]}}`. The base game's entry is `{1: 1843, 2: 1, 3: 1, 4: 3, 6: 1}` (`2: 1`, not `2: 2`
  like DLC); some entries also carry `5: 0`, and some omit `3`/`4`. The real list has 45 entries.
- **OverlayRsp** `5 {3 {1: req_id, 2: 1}}`.
- **StoreRsp** `14 {1 {1: req_id, 2: 1, 3: [catalogue]}}`; the unprompted push is `14 {2: {}}`.
- **AvatarRsp** `7 {1 {1: req_id, 2: 65,536 raw bytes, 3: 1}}` — no width/height fields; 4 bytes per pixel with alpha last (`…ff`).
- **InitRsp.6** CD-key entries always write `2`, even empty (the base game's entry is `{1: 1843, 2: ""}`).
- **InitRsp.2** account strings: `1` profile id (UUID; same as the user id the launcher logs), `2`, `3`, `5` three different names
  (which is display name vs. username is a guess), `4` email, `6` two-letter country.
- Request ids are `n << 16` for the first request of a kind and then count up (`65536, 65537, …`).

## UbiServices Steam sign-in (for upc-lite)
Sources: the real launcher's own log (`Ubisoft Game Launcher\logs\launcher_log.txt`) and the recon session log. No HTTPS traffic
was captured (the sniffer only sees pipes), so items marked *unconfirmed* are best guesses until the first live run.

- **Endpoint (confirmed):** `POST https://public-ubiservices.ubi.com/v3/profiles/sessions`. The launcher logs
  `Login Type: ticket, platform: Steam`; when the Steam account isn't linked this call returns **401** and the launcher logs
  `AccountsNotLinked` / "Steam account not linked".
- **`Ubi-AppId` must be the game's, not the launcher's.** Ubisoft Connect PC's own id is
  `f68a4bb5-608a-4ff2-8123-be8ef797e0a6` (it posts metrics to `/v2/applications/<that id>/…`), but signing in with it got
  `401 {"message":"Steam ticket is invalid"}` for every ticket on the first live run (Task 5). That message means
  UbiServices accepted the `steam t=` scheme and asked Steam to validate the ticket, and Steam refused. The ticket is minted
  for the game's Steam app: `22.9` decodes as a standard Steam auth ticket whose ownership section names app `359550`
  (= `22.4`) and the handshake's SteamID. So UbiServices has to validate it under the Steam app its application id maps to,
  which means the game's id. Rainbow Six Siege (product `1843`) is `e3d5ea9e-50bd-43b7-88bf-39794f4e3d40`. The real launcher
  hands this id to the game as `InitRsp.22 {1: <app id>}` (seen in `siege-1`, together with `InitRsp.11`–`23`, which
  upc-lite doesn't send yet). The product-config schema shipped with the launcher (`data/resources/product_config_schema_2_0.yml`)
  also has a per-product `app_id`/`space_id`. upc-lite picks the id from the `-upc_uplay_id` product
  (`auth::ubi_app_id_for_product`), and `UPC_LITE_UBI_APP_ID` overrides it. With Siege's id the second live run got
  **403 "The operation is not allowed."** instead of 401, so the ticket was accepted under that id and something else
  in the request differs from the real launcher's.
- **Capturing the real request:** `upc.exe` is packed (`.ubx*` sections; its import table only shows
  `Secur32!DecryptMessage`, `WINHTTP!WinHttpCloseHandle` and the like). `tools/sniffer/sniff_http.py` attaches only to
  `upc.exe` and hooks Schannel (`sspicli!EncryptMessage`/`DecryptMessage`) plus the WinHTTP request APIs. It records
  just the shape of each `/profiles/sessions` exchange, already redacted: method, path, header names, the values of
  non-secret headers, the `Authorization` scheme with the first 12 characters and the length of the credential, JSON
  body keys, and the response status and error message.
- **`Authorization` (unconfirmed):** upc-lite sends `steam t=<ticket>` with `Ubi-RequestedPlatformType: uplay` and body `{}`,
  trying `22.9` (hex session ticket), then `22.7.2` (base64), then `22.2.5` (hex) while the answer is 401; any other error
  stops. The log line `UbiServices Steam login succeeded ticket=…` names the one that worked.
- **Response fields used:** `ticket` (→ `InitRsp.8`), `profileId`, `userId`, `nameOnPlatform`, `sessionId`, `expiration`,
  `clientIpCountry`.
- **Follow-up (unconfirmed):** `GET /v3/users/{userId}` with `Authorization: Ubi_v1 t=<ticket>`, `Ubi-SessionId`, `Ubi-AppId`
  for `username`, `email`, `country`. Best effort: if it fails, username falls back to `nameOnPlatform`, email to empty,
  country to `clientIpCountry`.
- Other UbiServices calls the real launcher makes (not needed by Siege as far as we know): `/v1/profiles/<id>/global/ubiconnect/playsession/api/sessions`,
  `/v3/profiles/me/events`, `/v1/profiles/<id>/playerAchievements/registrations/steam`.

## Where friends come from
**Not from the launcher.** Siege never asked upc for a friend list; it gets friends from Ubisoft itself using the ticket from InitRsp, and only asks upc for the friends' **avatars** (`10 → 7`).

## Needs dmx?
- Ticket (`InitRsp.8`): UbiServices session from the Steam ticket — **no dmx**.
- Account info (`InitRsp.2`): UbiServices profile — **no dmx**.
- Owned products (`InitRsp.5`, `ProductRsp`) and CD keys (`InitRsp.6`): come from the launcher's **ownership** service (dmx) in the real client. **Open question:** does Siege work if these list only 1843 (or a cached list), with no CD keys?
- Avatars: public Ubisoft avatar CDN by profile id (to confirm), so **no dmx**.
- Store catalogue: could be an empty list if Siege accepts it (Steam copies buy through Steam anyway) — **open question**.

## Open questions (for phase 2)
1. Exact UbiServices call to turn the Steam ticket(s) from the handshake into a session — endpoint and `steam t=` scheme now known to be parsed; the game's app id (not Connect's) and which of `22.2`/`22.7`/`22.9` succeeds still to confirm live (see above).
2. Does Siege accept a minimal owned-products list / no CD keys / empty store?
3. What request `8.3 {2: 6}` is.
4. What `InitRsp.9` is.
5. Whether `TicketPush` (ticket refresh) is sent during long sessions — capture was ~1 minute.
6. Avatar pixel format (RGBA vs BGRA) and size field layout in `7`.
7. Whether any of the unused pipes must exist for Siege or `UbisoftGameLauncher` to proceed.

## Sniffer blind spots
The sniffer sees `ReadFile`/`WriteFile` and completions via `GetOverlappedResult(Ex)` / `GetQueuedCompletionStatus(Ex)`.
It does **not** see `ReadFileEx` (APC completion) or threadpool I/O completed through `NtRemoveIoCompletion`.
The Ubisoft pipes captured fine, but a pipe that shows only `out` traffic may be one of those cases.
