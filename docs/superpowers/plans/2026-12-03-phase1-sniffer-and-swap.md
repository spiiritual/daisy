# upc-lite Phase 1 — Swap Tool, Pipe Sniffer, Capture — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Build a reversible swap tool, record the real launcher↔Siege pipe traffic, and write down the protocol so the phase-2 server can be planned.

**Architecture:** A Rust workspace (`upcswap` swap tool + `pipe-fixture` test pipe server). A Frida-based sniffer (Python host + JS agent) that attaches **only to `upc.exe`** and logs named-pipe reads/writes to JSONL. A Python decoder turns captures into readable, schema-less protobuf dumps. Phase 2 (server, sign-in, friends) is planned after Task 5 from `docs/protocol.md`.

**Tech Stack:** Rust 1.100 (`windows-sys`, `tempfile` for tests), Python 3.13 stdlib + `frida` 17.9 (installed), unittest, git.

**Spec:** `C:\Users\andrew\upc-lite\docs\design.md`

## Global Constraints

- Never attach to, inject into, or open handles to any process other than `upc.exe`. The sniffer must refuse other targets.
- Never modify Siege's game files.
- The real launcher must always be restorable in one command; no operation may overwrite or delete the only copy of the real `upc.exe`.
- Live captures run on a **throwaway Ubisoft account** first.
- Launcher dir: `C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher`. Real binary kept as `upc.real.exe` while lite is installed.
- Captures contain auth tickets: `captures/` is git-ignored and never committed or shared.
- Project root: `C:\Users\andrew\upc-lite\`.

## Review Focus

1. Ubisoft's updater replaces `upc.exe` with a new real one while lite is installed → `status` reports `Inconsistent`, and `restore` keeps the newer real `upc.exe` and deletes the stale `upc.real.exe`. (Task 1 test `restore_after_updater_overwrite`)
2. `install` run twice → second run is a no-op; `upc.real.exe` is never overwritten by the lite binary. (Task 1 test `install_twice_keeps_real`)
3. Install/restore while Ubisoft Connect is running → refuses with `SwapError::LauncherRunning`, nothing touched. (Task 1 test `refuses_while_running`)
4. Sniffer pointed at a non-`upc.exe` process (e.g. `RainbowSix.exe`) → refuses. (Task 3 test `test_refuses_non_upc`)
5. A message split across two overlapped reads, or two messages in one read → decoder reassembles per-stream before framing. (Task 4 test `test_reassembles_split_frames`)

---

### Task 1: Repo + `upcswap` swap tool

**Files:**
- Create: `Cargo.toml` (workspace, members `crates/*`), `.gitignore` (`target/`, `captures/`)
- Create: `crates/upcswap/Cargo.toml`, `crates/upcswap/src/lib.rs`, `crates/upcswap/src/main.rs`
- Test: `crates/upcswap/tests/swap.rs`

**Interfaces:**
- Produces:
  - `pub const LITE_MARKER: &[u8] = b"UPC-LITE-MARKER-v1";` (phase-2 binary embeds this)
  - `pub enum State { Real, Lite, Missing, Inconsistent(String) }`
  - `pub enum SwapError { LauncherRunning, NotLiteBinary, NothingToRestore, Io(std::io::Error) }`
  - `pub fn status(dir: &Path) -> State`
  - `pub fn install(dir: &Path, lite_exe: &Path, upc_running: bool) -> Result<(), SwapError>`
  - `pub fn restore(dir: &Path, upc_running: bool) -> Result<(), SwapError>`
  - CLI: `upcswap status|install <lite.exe>|restore [--dir <path>]`; `main` computes `upc_running` from the process list (`upc.exe`) and maps `PermissionDenied` to "run as administrator".

State rules: `Lite` = `upc.exe` contains `LITE_MARKER` and `upc.real.exe` exists. `Real` = `upc.exe` lacks marker and no `upc.real.exe`. `Inconsistent` = any other combination (e.g. real `upc.exe` + leftover `upc.real.exe`). `Missing` = no `upc.exe`.

- [ ] **Step 1:** `git init` in project root; add `.gitignore`, `docs/design.md`, this plan; commit `"docs: design and phase 1 plan"`.
- [ ] **Step 2: Write failing tests** in `tests/swap.rs`, each using a `tempfile::TempDir` as `dir` with a fake real `upc.exe` (`b"REAL"`) and a fake lite exe (`b"xx" + LITE_MARKER`):
  - `install_then_restore_roundtrip`: install → `status == Lite`, `upc.real.exe` bytes == `b"REAL"`; restore → `status == Real`, `upc.exe` bytes == `b"REAL"`, no `upc.real.exe`.
  - `install_twice_keeps_real`: install twice → `upc.real.exe` bytes still `b"REAL"`.
  - `refuses_while_running`: `install(.., true)` and `restore(.., true)` → `Err(LauncherRunning)`, files unchanged.
  - `rejects_non_lite_binary`: lite exe without marker → `Err(NotLiteBinary)`.
  - `restore_after_updater_overwrite`: install, then overwrite `upc.exe` with `b"REAL2"` → `status` is `Inconsistent(_)`; restore → `upc.exe == b"REAL2"`, no `upc.real.exe`.
  - `restore_when_real_is_noop_error`: restore on untouched dir → `Err(NothingToRestore)`, `upc.exe` unchanged.
- [ ] **Step 3:** `cargo test -p upcswap` → FAIL (functions not defined).
- [ ] **Step 4:** Implement `lib.rs` per the interfaces; renames, not copies, for the real binary; write the lite copy to `upc.exe.tmp` then rename so a failed copy never leaves `upc.exe` missing. Implement `main.rs`.
- [ ] **Step 5:** `cargo test -p upcswap` → all 6 PASS.
- [ ] **Step 6:** Commit `"feat(upcswap): reversible upc.exe swap tool"`.

### Task 2: `pipe-fixture` — test pipe server shaped like the launcher

**Files:**
- Create: `crates/pipe-fixture/Cargo.toml` (dep `windows-sys` with `Win32_System_Pipes`, `Win32_Storage_FileSystem`, `Win32_System_IO`, `Win32_Foundation`, `Win32_System_Threading`), `crates/pipe-fixture/src/main.rs`

**Interfaces:**
- Produces CLI:
  - `pipe-fixture server <pipe-name> <count>`: `CreateNamedPipeW(\\.\pipe\<name>, FILE_FLAG_OVERLAPPED)`, waits for a client, does `<count>` overlapped `ReadFile` + `GetOverlappedResult(wait=TRUE)` cycles, `WriteFile`s each received buffer back reversed, prints `ready` on stdout once the pipe exists.
  - `pipe-fixture client <pipe-name> <hex>...`: connects, writes each hex payload as a separate write, reads each reply, prints replies as hex one per line.

- [ ] **Step 1:** Implement both modes.
- [ ] **Step 2:** Verify: in one shell `cargo run -p pipe-fixture -- server upclite_test 2`; in another `cargo run -p pipe-fixture -- client upclite_test 0a0b 0c0d0e` → prints `0b0a` and `0e0d0c`.
- [ ] **Step 3:** Commit `"test: overlapped named-pipe fixture"`.

### Task 3: Sniffer (Frida agent + host)

**Files:**
- Create: `tools/sniffer/agent.js`, `tools/sniffer/sniff.py`
- Test: `tools/sniffer/test_sniff.py`

**Interfaces:**
- Consumes: `pipe-fixture` binary from Task 2 (test copies it into a temp dir **named `upc.exe`**).
- Produces:
  - `sniff.py` CLI: `python -I tools/sniffer/sniff.py --out <file.jsonl> [--wait | --pid N]`. `--wait` polls every 50 ms for a new `upc.exe` and attaches; stays running and re-attaches if `upc.exe` restarts (the real chain kills and restarts it). Ctrl+C stops.
  - `pick_target(procs: list[tuple[int, str]], pid: int | None) -> int` — returns a pid whose name is `upc.exe` (case-insensitive); raises `ValueError("refusing to attach to <name>")` otherwise.
  - JSONL events (one per line):
    - `{"ev":"open","t":float,"pid":int,"handle":"0x..","pipe":"\\\\.\\pipe\\..."}`
    - `{"ev":"io","t":float,"pid":int,"handle":"0x..","pipe":str|null,"dir":"out"|"in","data":"<hex>"}`
- Agent hooks (all in `kernelbase.dll`, the process is 64- or 32-bit — use `Module.getExportByName`):
  - `CreateNamedPipeW`, `CreateFileW` (paths starting `\\.\pipe\`) → map handle → pipe name, emit `open`.
  - `WriteFile` → emit `out` with `nNumberOfBytesToWrite` bytes at call time.
  - `ReadFile` → sync: on leave, emit `in` with `*lpNumberOfBytesRead` bytes. Overlapped (`lpOverlapped != NULL`): remember `overlapped → (handle, buffer)`.
  - `GetOverlappedResult`, `GetOverlappedResultEx` → on success leave, look up the overlapped, emit `in` with `*lpNumberOfBytesTransferred` bytes, forget it.
  - `GetQueuedCompletionStatus`, `GetQueuedCompletionStatusEx` → same lookup by returned overlapped pointer(s).
  - `CloseHandle` → forget handle.

- [ ] **Step 1: Write failing tests** in `test_sniff.py` (unittest):
  - `test_refuses_non_upc`: `pick_target([(10,"RainbowSix.exe")], 10)` raises `ValueError`; `pick_target([(7,"UPC.EXE")], None) == 7`.
  - `test_captures_fixture_traffic` (integration, skipped if `target/debug/pipe-fixture.exe` missing): copy fixture to `<tmp>/upc.exe`, start `server upclite_sniff 2`, wait for `ready`, run sniffer `--pid` on it into `<tmp>/cap.jsonl`, run fixture `client upclite_sniff 0a0b 0c0d0e`, stop sniffer. Assert captured `in` data == `["0a0b","0c0d0e"]`, `out` data == `["0b0a","0e0d0c"]`, all events with `pipe` ending `upclite_sniff`.
- [ ] **Step 2:** `cargo build -p pipe-fixture && python -I -m unittest tools/sniffer/test_sniff.py -v` → FAIL.
- [ ] **Step 3:** Implement `agent.js` and `sniff.py`.
- [ ] **Step 4:** Re-run → both PASS.
- [ ] **Step 5:** Commit `"feat(sniffer): frida pipe sniffer for upc.exe"`.

### Task 4: Capture decoder

**Files:**
- Create: `tools/sniffer/decode.py`
- Test: `tools/sniffer/test_decode.py`

**Interfaces:**
- Produces:
  - `streams(events: list[dict]) -> dict[tuple[str, str, str], bytes]` — key `(pipe, handle, dir)`, value = concatenated `io` data in order.
  - `split_frames(data: bytes, scheme: str) -> list[bytes] | None` — schemes `"be32"`, `"le32"`, `"varint"` length prefixes; `None` if frames don't tile `data` exactly.
  - `guess_scheme(data: bytes) -> str` — first scheme whose `split_frames` succeeds with ≥1 frame, else `"raw"`.
  - `decode_pb(buf: bytes) -> list[tuple[int, int, object]] | None` — schema-less protobuf: `(field_no, wire_type, value)`; length-delimited values recursively decoded when they parse fully, else kept as bytes (shown as UTF-8 if printable); `None` if `buf` isn't valid protobuf.
  - CLI: `python -I tools/sniffer/decode.py <cap.jsonl>` → prints, per stream in first-seen order: pipe, direction, chosen scheme, then each frame as an indented field tree with timestamps of the first io event.

- [ ] **Step 1: Write failing tests** in `test_decode.py`:
  - `test_decode_pb_nested`: bytes for `{1: 150, 2: {3: "hi"}}` = `08 96 01 12 04 1a 02 68 69` → `[(1,0,150),(2,2,[(3,2,b"hi")])]`.
  - `test_decode_pb_rejects_garbage`: `b"\xff\xff\xff"` → `None`.
  - `test_split_be32`: `00000002 aabb 00000001 cc` → `[b"\xaa\xbb", b"\xcc"]`; same bytes with `"le32"` → `None`.
  - `test_reassembles_split_frames`: two `io` events on one stream, `"0000000308"` and `"9601"` → `streams()` value is `00000003 089601`, `guess_scheme == "be32"`, one frame decoding to `[(1,0,150)]`.
  - `test_streams_separate_directions`: same handle, one `in` and one `out` event → two keys.
- [ ] **Step 2:** `python -I -m unittest tools/sniffer/test_decode.py -v` → FAIL.
- [ ] **Step 3:** Implement `decode.py`.
- [ ] **Step 4:** Re-run → all PASS.
- [ ] **Step 5:** Commit `"feat(sniffer): capture decoder"`.

### Task 5: Live capture and protocol notes (with the user, throwaway account)

**Files:**
- Create: `docs/protocol.md`, `docs/protocol-names.txt`
- Local only (ignored): `captures/siege-<n>.jsonl`, `captures/siege-<n>.txt`

**Interfaces:**
- Produces `docs/protocol.md` sections that the phase-2 plan consumes: **Framing**, **Pipes used** (which of the 10, by which process), **Handshake** (game_start pipe, ordered), **Game requests** (ordered list: request → reply, field trees), **Pushes** (unsolicited messages), **Where friends come from**, **Needs dmx?** (yes/no with evidence), **Open questions**.

- [ ] **Step 1:** Extract every `mg::protocol::uplaydll` class name from `uplay_r264.dll` (RTTI `.?AV<Name>@uplaydll@protocol@mg@@`) and every `UPC_*` export into `docs/protocol-names.txt`.
- [ ] **Step 2:** Verify `git check-ignore captures/x.jsonl` prints the path.
- [ ] **Step 3:** User signs into the real Ubisoft Connect with the throwaway account, exits it from the tray. Start `python -I tools/sniffer/sniff.py --wait --out captures/siege-1.jsonl`. User launches Siege from Steam, reaches main menu, opens friends list, quits. Stop sniffer.
- [ ] **Step 4:** Expected: capture has `open` events for `game_start_ipc_pipe_` and at least one api pipe, and `io` events from game pids. If empty or attach failed, stop and report (likely causes: `upc.exe` anti-debug/packing blocks Frida, or IO goes through a function not hooked — check `NtReadFile`/`NtWriteFile` next).
- [ ] **Step 5:** `python -I tools/sniffer/decode.py captures/siege-1.jsonl > captures/siege-1.txt`; fill in `docs/protocol.md`, matching frames to names in `protocol-names.txt` (field numbers + the order of `UPC_*` calls).
- [ ] **Step 6:** Commit `"docs: pipe protocol notes from first capture"` (only `docs/`).
