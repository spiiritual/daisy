# upc-lite Phase 2 — Prototype Server, Steam Sign-In, Friends Avatars — Implementation Plan

> **For agentic workers:** Implement this plan task-by-task using TDD. Steps use checkbox (`- [ ]`) syntax for tracking. Keep commits small and scoped to one task each.

**Goal:** Build the windowless Rust `upc-lite` binary that replaces `upc.exe`, authenticates with UbiServices using the Steam ticket passed in the `game_start` handshake, serves the 3 Ubisoft named pipes (`game_start_ipc_pipe_`, `uplay_api_process_ipc_pipe_`, `uplay_ipc_pipe_`), and gets Steam → Rainbow Six Siege to the **online main menu** with working in-game friends + avatars at a fraction of the real launcher's memory and startup time.

**Architecture:** A new workspace crate `crates/upc-lite` (lib + bin). Async named-pipe server (`tokio::net::windows::named_pipe`) serving multi-instance pipes scoped to the current Windows session ID (`terminal_<sid>_<name>`). `prost` (`#[derive(prost::Message)]`, no external `protoc` needed) for `u32 BE`-framed protobuf messages matching `docs/protocol.md`. `reqwest` (`rustls-tls`) for UbiServices Steam-ticket authentication and avatar CDN fetching, behind traits (`AuthProvider`, `AvatarProvider`) so the entire pipe server is integration-tested offline.

**Tech Stack:** Rust (edition 2021), `tokio` (`rt-multi-thread`, `net`, `io-util`, `sync`, `macros`, `time`), `prost`, `reqwest` (`rustls-tls`, `json`, default-features = false), `serde` / `serde_json`, `tracing` / `tracing-subscriber`, `windows-sys` (`0.59`), `image` (`png`, `jpeg`, default-features = false, Task 6), `upcswap` (workspace dep for `LITE_MARKER`).

**Specs:**
- Design: `docs/design.md`
- Captured protocol: `docs/protocol.md`
- RTTI message names: `docs/protocol-names.txt`
- Local-only decoded capture (read-only reference, never commit or copy secrets from): `captures/siege-1.txt`

## Global Constraints

- **Anti-cheat safety:** Never attach to, inject into, or open handles to any Siege process (`RainbowSix.exe`, BattlEye, EAC, Sentinel). `upc-lite` only listens on named pipes and talks to Ubisoft's HTTPS endpoints.
- **Game files untouched:** Never modify any file in Siege's install directory.
- **Reversible swap:** `upc-lite.exe` must embed `upcswap::LITE_MARKER` (`UPC-LITE-MARKER-v1`) so `upcswap install` accepts it and `upcswap restore` always restores `upc.real.exe`.
- **Throwaway account first:** All live tests in Tasks 5–6 run on the throwaway Ubisoft account until proven stable.
- **No leaked secrets:** Never log UbiServices tickets, Steam tickets, emails, or CD keys in default log output (redact tokens), and never commit anything from `captures/`.
- **No `dmx` unless proven necessary:** Try UbiServices-only first (`InitRsp` with product `1843`, no CD keys, empty store). Only revisit `dmx` if Task 5 proves Siege refuses to reach the online main menu without ownership tokens/CD keys.
- **Unanswered requests:** Any unrecognized `uplay_ipc` request must be logged (`WARN` with field number, request ID if present, and truncated hex) and answered harmlessly or ignored without crashing or dropping the pipe.

## Review Focus

1. **Framed stream reassembly & cap:** Split reads, coalesced frames, and oversized length prefixes (> 4 MiB) are handled cleanly without OOM or panic. (Task 1 tests)
2. **Multi-stage reconnects:** Siege connects 3 separate times on both `uplay_api_process_ipc_pipe_` and `uplay_ipc_pipe_` during startup; the pipe server must create a fresh server instance immediately on each accept and not exit prematurely during stage handoffs. (Task 3 tests `handles_multi_stage_connections` + Task 4 grace-period shutdown)
3. **Marker survives release LTO/stripping:** `upc-lite.exe` (both debug and release) contains `UPC-LITE-MARKER-v1` and passes `upcswap::install`. (Task 4 test `binary_passes_upcswap_install`)
4. **No hardcoded session ID:** Pipe names derive `<sid>` at runtime via `ProcessIdToSessionId(GetCurrentProcessId(), ..)`. (Task 3)
5. **Token redaction:** Log output never prints raw Steam tickets or UbiServices tickets. (Task 2 test `redacts_tokens_in_debug`)

---

### Task 1: `upc-lite` crate scaffold, `u32 BE` framing, and protobuf messages

**Files:**
- Create: `crates/upc-lite/Cargo.toml`
- Create: `crates/upc-lite/src/lib.rs`
- Create: `crates/upc-lite/src/framing.rs`
- Create: `crates/upc-lite/src/proto.rs`
- Test: `crates/upc-lite/tests/proto_framing.rs`

**Interfaces:**
- Consumes: `docs/protocol.md` field layouts (and `captures/siege-1.txt` locally to verify exact nested field numbers and scalar wire types for `game_start`, `uplay_api_process`, `InitRsp`, `ProductRsp`, `OverlayRsp`, `StoreRsp`, `AvatarReq`/`AvatarRsp`).
- Produces:
  - `pub const MAX_FRAME_LEN: usize = 4 * 1024 * 1024;`
  - `framing::read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>>` (returns `Ok(None)` on clean EOF at frame boundary, `InvalidData` on truncated frame or `len > MAX_FRAME_LEN`)
  - `framing::write_frame<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> io::Result<()>`
  - `proto` module with `#[derive(prost::Message)]` structs for:
    - `game_start`: `GameStartIn` (extracting launcher build, product id `1843`, game exe/args, and `SteamBlock` fields `22.2`, `22.7`, `22.9`, SteamID, app id), `GameStartProgressOut` (`1.5.1.1`), `GameStartResultOut` (`2.1`).
    - `uplay_api_process`: `ProcessRegIn` (`2`), `ProcessRegOut` (`13`).
    - `uplay_ipc`: `IpcReq` (oneof/optional fields `1` Init, `8` Overlay, `10` Avatar, `20` Store, `23` Product) and `IpcRsp` (fields `1` InitRsp, `5` OverlayRsp, `7` AvatarRsp, `14` StoreRsp, `15` ProductRsp), plus `Account`, `ProductEntry`, `CdKeyEntry`.
    - `proto::inspect_unknown_req(raw: &[u8]) -> Option<(u32, Option<u32>)>` — lightweight raw protobuf tag scanner that extracts top-level field number (and `<sub>.1.1` request id if present) for logging unknown requests.

- [ ] **Step 1:** Inspect `captures/siege-1.txt` (if present locally) to confirm exact wire types (varint vs bytes vs string, packed vs unpacked) for `game_start` (`1.1`, `22.*`, `1.5.1.1`, `2.1`), `uplay_api_process` (`2`, `13`), and `uplay_ipc` (`1`, `23→15`, `8→5`, `20→14`, `10→7`). Record any clarified field layouts back in `docs/protocol.md` (with zero secrets).
- [ ] **Step 2:** Create `crates/upc-lite/Cargo.toml` (auto-discovered by workspace `members = ["crates/*"]`).
- [ ] **Step 3: Write failing tests** in `crates/upc-lite/tests/proto_framing.rs`:
  - `framing_roundtrip_and_split_reads`: write two frames, read back through a 1-byte-at-a-time reader → exact payloads, then `Ok(None)` at EOF.
  - `framing_rejects_oversized_and_truncated`: length > `MAX_FRAME_LEN` → `Err(InvalidData)`; truncated payload → `Err(UnexpectedEof)`.
  - `game_start_progress_and_result_wire_match`: encode the two progress frames and result frame and assert exact expected protobuf wire tags/values from `docs/protocol.md`.
  - `process_reg_roundtrip`: decode `2 {1: 1843, 2: 4242, 3: 33556736, 5: 1}` and encode `13 {1: 1, 3: 1, 4: 3, 6: 0}`.
  - `ipc_init_product_overlay_store_roundtrip`: encode/decode `InitRsp`, `ProductRsp`, `OverlayRsp`, `StoreRsp` and verify `req_id` echoing.
  - `inspect_unknown_req_extracts_field_and_req_id`: feed a synthetic unknown field `42 { 1 { 1: 65540 } }` → `Some((42, Some(65540)))`.
- [ ] **Step 4:** `cargo test -p upc-lite` → FAIL.
- [ ] **Step 5:** Implement `framing.rs` and `proto.rs`.
- [ ] **Step 6:** `cargo test -p upc-lite` → all PASS.
- [ ] **Step 7:** Commit `"feat(upc-lite): framing and protobuf message types"`.

---

### Task 2: UbiServices Steam-ticket authentication (`auth.rs`)

**Files:**
- Create: `crates/upc-lite/src/auth.rs`
- Test: `crates/upc-lite/tests/auth.rs`

**Interfaces:**
- Consumes: `SteamBlock` extracted from `game_start` (`Task 1`).
- Produces:
  - `pub struct AccountSession` (`profile_id`, `user_id`, `display_name`, `username`, `email`, `country`, `ticket`, `expiration: Option<String>`), with a custom `fmt::Debug` that redacts `ticket` and `email`.
  - `#[async_trait]` or boxed-future `pub trait AuthProvider: Send + Sync`:
    - `async fn login_steam(&self, steam: &SteamTickets) -> Result<AccountSession, AuthError>`
  - `pub struct UbiServicesAuth { client: reqwest::Client, base_url: String, app_id: String }` implementing `AuthProvider`.
  - `pub struct SteamTickets { pub steam_id: String, pub app_id: u32, pub auth_ticket_22_2: Option<String>, pub b64_ticket_22_7: Option<String>, pub session_ticket_22_9: Option<String> }`

- [ ] **Step 1: Confirm the exact UbiServices Steam login request.**
  - Check `captures/siege-1.txt` / recon logs (`C:\Users\andrew\upc-lite-recon\session.log` if present) and/or test `POST https://public-ubiservices.ubi.com/v3/profiles/sessions` (with `Ubi-AppId`, `Ubi-RequestedPlatformType: steam`, and `Authorization: steam_v1 t=<ticket>` vs `steam t=<ticket>`) to confirm which of `22.2` / `22.7` / `22.9` UbiServices expects, which `Ubi-AppId` Ubisoft Connect uses, and whether `email`/`country` come from the session response or a follow-up `GET /v3/users/me` / `GET /v3/profiles/me` call.
  - Document the exact endpoint, headers, and response fields in `docs/protocol.md` (no secrets).
- [ ] **Step 2: Write failing tests** in `crates/upc-lite/tests/auth.rs` using a local `tokio::net::TcpListener` mock HTTP server:
  - `login_steam_parses_session_and_headers`: verifies `Ubi-AppId`, `Authorization` header format, and parsed `AccountSession` fields.
  - `login_steam_surfaces_http_error`: 401/500 response → `Err(AuthError::HttpStatus(..))` without leaking the request token in the error message.
  - `redacts_tokens_in_debug`: `format!("{session:?}")` does not contain the raw ticket or email.
- [ ] **Step 3:** `cargo test -p upc-lite --test auth` → FAIL.
- [ ] **Step 4:** Implement `auth.rs`.
- [ ] **Step 5:** `cargo test -p upc-lite --test auth` → all PASS.
- [ ] **Step 6:** Commit `"feat(upc-lite): UbiServices Steam-ticket auth client"`.

---

### Task 3: Named-pipe server & protocol handler (`pipes.rs`, `handler.rs`)

**Files:**
- Create: `crates/upc-lite/src/handler.rs`
- Create: `crates/upc-lite/src/pipes.rs`
- Test: `crates/upc-lite/tests/pipe_server.rs`

**Interfaces:**
- Consumes: `framing`, `proto`, `auth::AuthProvider`.
- Produces:
  - `pipes::current_session_id() -> io::Result<u32>` (via `windows-sys` `ProcessIdToSessionId(GetCurrentProcessId(), &mut sid)`).
  - `pipes::PipeNames::for_session(sid: u32)` and `PipeNames::with_prefix(prefix: &str)` (for isolated test pipes).
  - `handler::AvatarProvider` trait (`async fn get_avatar(&self, profile_id: &str, size: u32) -> Option<AvatarData>`), with a `StubAvatarProvider` (returns `None` / empty) for Tasks 3–5; replaced in Task 6.
  - `handler::AppState`:
    - Holds `Arc<dyn AuthProvider>`, `Arc<dyn AvatarProvider>`, `RwLock<Option<AccountSession>>`, `Notify` (so `InitReq` waits briefly if `game_start` auth is still in flight), and active connection counter / last-disconnect timestamp for clean lifecycle shutdown.
  - `pipes::serve_all(names: PipeNames, state: Arc<AppState>, shutdown: CancellationToken / watch::Receiver<bool>) -> io::Result<()>`
    - Spawns accept loops for:
      1. `game_start_ipc_pipe_`
      2. `uplay_api_process_ipc_pipe_`
      3. `uplay_ipc_pipe_`
    - Immediately creates the next `ServerOptions::new().create(&pipe_path)` instance after each `server.connect().await` so concurrent/sequential clients never get `ERROR_PIPE_BUSY`.
    - Supports an optional `bind_stub_pipes: bool` flag to also accept-and-log connections on the unused pipes from `docs/protocol.md` if Task 5 reveals Siege probes any of them.
  - Request handling in `handler.rs`:
    - `game_start`: parse `GameStartIn` → call `auth.login_steam(...)` → store `AccountSession` → send 2 progress frames (`{3,123}`, `{1,113,4:1}`) + result frame (`2.1 {1:1, 2:0, 8:3, 9:[..]}`).
    - `uplay_api_process`: parse `ProcessRegIn` → log `(product, pid, api_ver)` → reply `ProcessRegOut {1:1, 3:1, 4:3, 6:0}`.
    - `uplay_ipc`:
      - `InitReq (1)` → wait for `AccountSession` (timeout e.g. 15s) → reply `InitRsp` (`1:1`, account, `3:1`, `4: product_id`, `5: [1843]`, `6: []`, `7:0`, `8: ticket`, `9: []`).
      - `ProductReq (23)` → reply `ProductRsp (15)` with req_id + product `1843` (`{1:1843, 2:2, 3:1, 4:3, 6:1}`).
      - `OverlayReq (8)` → reply `OverlayRsp (5)` (`5.3 {1: req_id, 2: 1}`).
      - `StoreReq (20)` → reply `StoreRsp (14)` with req_id + empty product list.
      - `AvatarReq (10)` → query `AvatarProvider`; reply `AvatarRsp (7)` with req_id + pixel data (or empty/not-found status when stubbed).
      - Unknown request → log `WARN` with `inspect_unknown_req` details; keep connection alive.

- [ ] **Step 1: Write failing integration tests** in `crates/upc-lite/tests/pipe_server.rs` (using a unique random pipe prefix per test and a `FakeAuthProvider`):
  - `full_launch_sequence_three_pipes`: connect to `game_start` and send a mock `GameStartIn` → assert 2 progress frames + 1 result frame; then connect 3 sequential clients to `uplay_api_process` and `uplay_ipc` → assert `ProcessRegOut`, `InitRsp` (with fake ticket + account), `ProductRsp`, `OverlayRsp`, `StoreRsp`.
  - `handles_multi_stage_connections`: open two concurrent `uplay_ipc` clients simultaneously → both receive valid replies.
  - `unknown_ipc_request_does_not_drop_connection`: send unknown field `42`, then send `ProductReq (23)` on the same pipe → `ProductRsp` still arrives cleanly.
- [ ] **Step 2:** `cargo test -p upc-lite --test pipe_server` → FAIL.
- [ ] **Step 3:** Implement `handler.rs` and `pipes.rs`.
- [ ] **Step 4:** `cargo test -p upc-lite --test pipe_server` → all PASS.
- [ ] **Step 5:** Commit `"feat(upc-lite): named-pipe server and protocol handler"`.

---

### Task 4: `upc-lite` binary entrypoint, `LITE_MARKER`, lifecycle & logging (`main.rs`)

**Files:**
- Create: `crates/upc-lite/src/main.rs`
- Modify: `crates/upc-lite/Cargo.toml` (add `upcswap = { path = "../upcswap" }`)
- Test: `crates/upc-lite/tests/binary.rs`

**Interfaces:**
- Produces `upc-lite.exe`:
  - Embeds `upcswap::LITE_MARKER` in a way the linker cannot strip (e.g. `#[used] static LITE_MARKER_REF: &[u8] = upcswap::LITE_MARKER;` and reference its length at startup log).
  - Windowless in release (`#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]`).
  - Tolerant CLI parsing: accepts `-upc_uplay_id <id>`, `-uplay_steam_mode`, `-upc_game_starter`, `--bind-stub-pipes`, and ignores any unknown Ubisoft launcher flags (logging them at `INFO`).
  - File logger writing to `%LOCALAPPDATA%\upc-lite\upc-lite.log` (overridable via `UPC_LITE_LOG_DIR`, level via `UPC_LITE_LOG`, default `info`).
  - Single-instance named mutex (`Local\upc-lite-session-<sid>`): if another `upc-lite` is already running in this session, log and exit `0` immediately so a second `upc.exe` spawn doesn't collide on pipes.
  - Clean auto-exit: once at least one `uplay_ipc` connection has been served and all `uplay_ipc` connections have been closed continuously for a grace period (e.g. 15 seconds, covering Siege's 3-stage restart), shut down cleanly. Also support Ctrl+C in debug mode.

- [ ] **Step 1: Write failing tests** in `crates/upc-lite/tests/binary.rs`:
  - `binary_passes_upcswap_install`: builds/locates `upc-lite.exe` (`env!("CARGO_BIN_EXE_upc-lite")`), runs `upcswap::install` into a `TempDir` containing a fake real `upc.exe`, asserts `State::Lite` and round-trip `upcswap::restore` → `State::Real`.
  - `cli_accepts_ubisoft_flags`: unit test in `main.rs` (or `lib.rs`) parsing `["-upc_uplay_id", "1843", "-uplay_steam_mode", "-upc_game_starter", "-unknown_flag", "foo"]` → succeeds without error.
- [ ] **Step 2:** `cargo test -p upc-lite --test binary` → FAIL.
- [ ] **Step 3:** Implement `main.rs`.
- [ ] **Step 4:** `cargo test -p upc-lite` → all PASS.
- [ ] **Step 5:** Verify release binary also retains the marker: `cargo build --release -p upc-lite -p upcswap` and verify `upcswap` recognises `target/release/upc-lite.exe` (or run a check).
- [ ] **Step 6:** Commit `"feat(upc-lite): windowless binary, lifecycle, logging, and marker"`.

---

### Task 5: First live swap test on throwaway account (with the user)

**Files:**
- Modify: `docs/protocol.md` (update Open Questions with live test results; zero secrets)
- Modify: `crates/upc-lite/src/*` (only if protocol gaps are discovered)

- [ ] **Step 1:** Ensure Ubisoft Connect is closed. Run `target\release\upcswap.exe status` → verify `real Ubisoft Connect is installed`.
- [ ] **Step 2:** Run (as Administrator) `target\release\upcswap.exe install target\release\upc-lite.exe` → verify `upcswap status` reports `upc-lite is installed`.
- [ ] **Step 3:** User launches Rainbow Six Siege from Steam on the **throwaway account**.
- [ ] **Step 4:** Observe and inspect `%LOCALAPPDATA%\upc-lite\upc-lite.log`:
  - Did `game_start` handshake succeed and UbiServices login return a valid ticket?
  - Did Siege connect to `uplay_api_process` and `uplay_ipc`, receive `InitRsp`, and reach the **online main menu**?
  - Did Siege send any unrecognized requests (check `WARN` lines) or fail on minimal owned products (`1843` only) / missing CD keys / empty store / missing stub pipes?
  - Did the friends list populate in-game?
  - Record `upc-lite.exe` RSS memory and startup time vs. real `upc.exe` (~520 MB).
  - Verify `upc-lite.exe` exits cleanly ~15s after quitting Siege.
- [ ] **Step 5:** If any gap blocks the online main menu, fix it in `crates/upc-lite` with a regression test and re-test. (If Siege proves to require real owned-product lists or CD keys from `dmx`, stop and document the exact failure in `docs/protocol.md` before designing a `dmx` step.)
- [ ] **Step 6:** Test `target\release\upcswap.exe restore` (as Administrator) → verify `upcswap status` reports `real Ubisoft Connect is installed`.
- [ ] **Step 7:** Update `docs/protocol.md` with confirmed answers to Open Questions #1–#4 and #7; commit `"docs: update protocol notes from first upc-lite live test"`.

---

### Task 6: Friends' avatars (`AvatarReq` → `AvatarRsp`) & session polish

**Files:**
- Create: `crates/upc-lite/src/avatars.rs`
- Modify: `crates/upc-lite/Cargo.toml` (add `image = { version = "0.25", default-features = false, features = ["png", "jpeg"] }`)
- Modify: `crates/upc-lite/src/handler.rs`, `crates/upc-lite/src/main.rs`
- Test: `crates/upc-lite/tests/avatars.rs`

**Interfaces:**
- Consumes: `AvatarReq` (`10 {1 {1: req_id, 2: profile_id, 3: size_enum}}`).
- Produces:
  - `avatars::CdnAvatarProvider` implementing `handler::AvatarProvider`:
    - Fetches avatar PNG/JPEG from Ubisoft's public avatar CDN (`https://ubisoft-avatars.akamaized.net/<profile_id>/default_146_146.png` — verify exact URL and size mapping for `size_enum` 1/2/3).
    - Decodes and resizes to the exact dimensions expected by `AvatarRsp` (128×128 = 65,536 bytes for size `2`, matching `docs/protocol.md`), converting to the confirmed pixel byte order (RGBA vs BGRA — inspect `siege-1` capture locally to confirm).
    - Caches decoded bytes in memory (per `(profile_id, size)`) and falls back gracefully on 404/network error without blocking other `uplay_ipc` requests.

- [ ] **Step 1:** Inspect one `AvatarRsp (7)` frame in `captures/siege-1.txt` to confirm the exact field numbers (req_id, status/result, width/height if any, raw pixel bytes field) and pixel format (RGBA vs BGRA). Document the layout in `docs/protocol.md`.
- [ ] **Step 2: Write failing tests** in `crates/upc-lite/tests/avatars.rs`:
  - `fetches_decodes_resizes_and_caches_avatar`: mock HTTP server serves a small PNG → `CdnAvatarProvider` returns exact `128 * 128 * 4` bytes in expected channel order, and a second call hits the in-memory cache (mock server sees only 1 request).
  - `handles_404_gracefully`: mock 404 → returns `None` without panicking.
- [ ] **Step 3:** `cargo test -p upc-lite --test avatars` → FAIL.
- [ ] **Step 4:** Implement `avatars.rs` and wire `CdnAvatarProvider` into `main.rs`.
- [ ] **Step 5:** `cargo test -p upc-lite` → all PASS.
- [ ] **Step 6:** Live verify on throwaway account: open Siege friends list, confirm friends' avatars render with correct colors (not red/blue swapped).
- [ ] **Step 7:** Commit `"feat(upc-lite): fetch and cache friends avatars from Ubisoft CDN"`.
