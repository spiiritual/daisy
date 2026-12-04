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

## Where friends come from
**Not from the launcher.** Siege never asked upc for a friend list; it gets friends from Ubisoft itself using the ticket from InitRsp, and only asks upc for the friends' **avatars** (`10 → 7`).

## Needs dmx?
- Ticket (`InitRsp.8`): UbiServices session from the Steam ticket — **no dmx**.
- Account info (`InitRsp.2`): UbiServices profile — **no dmx**.
- Owned products (`InitRsp.5`, `ProductRsp`) and CD keys (`InitRsp.6`): come from the launcher's **ownership** service (dmx) in the real client. **Open question:** does Siege work if these list only 1843 (or a cached list), with no CD keys?
- Avatars: public Ubisoft avatar CDN by profile id (to confirm), so **no dmx**.
- Store catalogue: could be an empty list if Siege accepts it (Steam copies buy through Steam anyway) — **open question**.

## Open questions (for phase 2)
1. Exact UbiServices call to turn the Steam ticket(s) from the handshake into a session (which of `22.2`/`22.7`/`22.9` it wants).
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
