# Daisy — Millennium plugin (prototype)

Puts Ubisoft games into Steam's own library as **native-looking entries**, not `shortcuts.vdf` non-Steam
shortcuts. They get Steam's list row and icon, its details page (hero, logo, PLAY / INSTALL / STOP), its "Running"
state, last-played and play-time stats, search, the All / Installed filters, and its exit-game dialog. PLAY runs
`daisy-daemon run <product id>`.

The games are your real Ubisoft library: `daisy-daemon library --json` signs in every stored account, reads what each
owns from Ubisoft's demux `ownership_service`, keeps the playable base games (no DLC, packages, test servers) and
merges them with the installed ones. **A game you already own on Steam is not added**, so it isn't listed twice: on
the test account, Rainbow Six Siege (Steam `359550`) and a Steam-bought Watch_Dogs 2 (`447040`) stay as their real
Steam entries, and only UNO (`3352`, not on this Steam account) becomes a Daisy entry. Owned games that aren't
installed get INSTALL: Steam's dialog asks for an install folder, `daisy-daemon install` downloads the game in the
background, and the library shows Steam's own DOWNLOADING state with progress until the button turns into PLAY.
Manage → Uninstall runs `daisy-daemon uninstall`.

## Install and test

```powershell
cargo build -j 4 -p daisy-daemon -p daisy-app  # or --release; install.ps1 prefers target\release
.\plugins\millennium\install.ps1               # builds the frontend, copies to <Steam>\millennium\plugins\daisy,
                                               # and daisy-daemon.exe / daisy-app.exe into its bin\
```

The installed folder has the same layout as a release zip (see [Release packaging](#release-packaging)). The plugin
runs `bin\daisy-daemon.exe` when present, which finds the overlay `bin\daisy-app.exe` next to itself. Without a
`bin\` daemon it falls back to `backend\daisy.json` (`daemon_path`), `%DAISY_DAEMON%`, `%LOCALAPPDATA%\daisy` and the
Ubisoft launcher, in that order. A running `daisy-daemon.exe` / `daisy-app.exe` is moved aside to `<name>.old`
instead of failing the copy. `backend\data\` (your state) is kept across reinstalls.

Then in Steam open **Millennium → Plugins**, enable **Daisy**, and let Steam reload. Alternatively, close Steam and
run `install.ps1 -Enable`, then start Steam. Millennium rewrites `config.json` on exit, so the script refuses to
edit it while Steam runs. To remove the plugin, run `install.ps1 -Uninstall`.

Sign in first if you haven't: `daisy-daemon login` (then `daisy-daemon library` shows what the plugin will list).

What to check:
1. **Library → All games**: your Ubisoft games, each once. UNO (with icon) is listed, and *Installed* shows it too.
   Games you also own on Steam (Siege, for example) appear only as their Steam entries. `window.__DAISY.deduped`
   lists what was left out for that reason.
2. Open UNO: native hero, logo and a green **PLAY**. Click it: `daisy-daemon run 3352` starts detached, the button
   turns into **STOP**, and the list shows *UNO – Running*. When the game exits (or you STOP → Confirm), the page
   returns to PLAY and shows **Last played / Play time**.
3. On UNO's page, click **Store Page**, **Community Hub**, **Discussions**, **Guides** and **Support**. Each opens
   the real UNO page on Steam (app `470220`), not a dead synthetic id. The Activity section shows UNO's real news.
4. An owned game that isn't installed shows a blue **INSTALL**. Clicking it opens Steam's dialog "Install <game>"
   with an **Install folder** field (default `%LOCALAPPDATA%\daisy\games\<game>`; the parent folder you pick
   becomes the next default). **Install** starts `daisy-daemon install <id> --dir <folder> --json` in the
   background: the page shows **PAUSE** and **DOWNLOADING / 42% Complete** with Steam's
   progress bar, and the list shows *<game> – 42%*. **PAUSE** asks "Stop downloading <game>?": stopping keeps the
   downloaded data, and INSTALL again resumes in the same folder. When the install finishes, the button turns into a
   green **PLAY**.
5. **Manage → Uninstall** asks "Uninstall <game>? This will remove the game files from <folder>. Your saves will be
   kept." and runs `daisy-daemon uninstall <id> --json` (UNINSTALLING while it runs, then INSTALL again). If files
   are in use, Steam's alert shows daisy-daemon's message and nothing changes: close the game and uninstall again.
6. Logs: Millennium's plugin log for `daisy` (backend; accounts that couldn't be read are logged there), and the
   SharedJSContext console (`[daisy]` lines) at `http://127.0.0.1:8080` when CEF debugging is enabled.
   `window.__DAISY` holds the live instance (`games`, `deduped`, `refresh()`, `keptAway`).

Tests: `python -m pip install lupa` then `python plugins/millennium/tests/test_backend.py` (the backend runs under
LuaJIT with Millennium's modules mocked). The job tests run real background jobs against a stand-in daemon (a `.cmd`
running a small Python script that prints scripted NDJSON), so the spawn, `tasklist`, `taskkill` and file tailing are
the real ones: start → poll → cancel → resume → finish → PLAY with `--exe` (and a caller-supplied `start_exe` ignored), a PID reused by another `cmd` treated as dead and not killed, uninstall failing on a locked file then
succeeding, a daemon that dies without a result, the remembered folder, and folder validation; UPDATE of a tracked
install (`library --install "<id>=<dir>"`, then `update <id> --dir … --account … --json` to the end, clearing
`update_available`) and of a registry install (no `--dir`); Add account (a detached `login`, polled, with and without
a new account), Set Default and Remove (malformed or unknown profile ids never reach a command line), and the
per-game account passed as `--account` to `run` / `install` / `update`. Helper tests run PowerShell to show that curly-quote injection (`Tom Clancy’; Write-Output INJECTED; ’x`) works against naive quoting and not against `ps_quote`, and check the bounded read of a multi-MB job file. Set
`DAISY_DAEMON=<path to daisy-daemon.exe>` to also run it against the real daemon: `library --json` and
`accounts --json` (this signs the stored accounts in), a detached `run 999999`, and `install` / `uninstall` jobs for
product 999999, which fail with `NotOwned` / `NotInstalled` without downloading or deleting anything. The daemon side:
`cargo test -j 4 -p daisy-daemon` (`tests/library.rs`).

Self-update tests:
- **The real `updater.ps1`** runs against a local stand-in for the GitHub API and release downloads (`-TestApiUrl`,
  a test-only parameter; the zip comes through a 302 like GitHub's). The fake installed plugin has a running
  `bin\daisy-daemon.exe`. The tests check that:
  - a valid v0.2.0 replaces the plugin, moves the running exe aside and keeps `backend\data\` (state, avatars),
    `backend\daisy.json` and unrelated files;
  - a SHA256 mismatch, a checksum file for another name, zip-slip (`../`, `C:/`), `backend/data/…` or
    `backend/daisy.json` entries, a manifest version that doesn't match the tag, a non-`vX.Y.Z` tag, or an asset
    URL from another origin each leave the folder byte-for-byte unchanged;
  - an equal, older or prerelease version, or no release at all (404), does nothing;
  - `-TestApiUrl` without `DAISY_UPDATER_TEST=1` fetches nothing.
- **Semver, URL and zip-entry rules** are checked by dot-sourcing the same script (`-LibraryOnly`), and so are
  the download timeouts, against a server that stalls and one that trickles a byte at a time.
- **`main.lua`:** the 6-hour throttle (with a fake clock), one updater at a time, a stuck updater killed after
  15 minutes, the restart prompt once per version (and never when Steam already runs it), sanitised status, and
  `RestartSteam`.
- **`restart_steam.cmd`** runs for real with a copy of `ping.exe` standing in for Steam, in a folder named
  `Games & Apps & echo INJECTED` (no second command may run).
- **`package.ps1 -SkipBuild`** runs from a temporary copy of the plugin with user data and temp files planted in
  it (the real `backend\` is never touched), and the test checks that its zip contains exactly the release files (no data,
  `daisy.json` or temp files), that the `.sha256` file is correct and that the 7-size `daisy.ico` is there. The
  updater then installs that exact zip.

## Layout

| Path | What it is |
|---|---|
| `plugin.json` | Millennium manifest (`backendType: "lua"`; Millennium 3.x dropped Python backends); its `version` is the release version |
| `backend/main.lua` | Exported functions `GetLibrary`, `Launch`, `GetStatus`, `Stop`, `GetInstallDefaults`, `StartInstall`, `StartUpdate`, `StartUninstall`, `CancelJob`, `GetJobStatus`, `GetAccounts`, `AddAccount`, `GetLoginStatus`, `SetDefaultAccount`, `RemoveAccount`, `SetGameAccount`, `GetAvatar`, `GetRuntimeStatus`, `SetRuntimeEnabled`, `GetRuntimeJobStatus`, `CheckForUpdates`, `GetUpdateStatus`, `RestartSteam`, `Log`; lifecycle `on_load` → `millennium.ready()` |
| `backend/runtime_setup.ps1` | The **Replace Ubisoft Connect** switch's administrator step: `daisy-daemon setup` / `setup --restore` elevated (run detached by `SetRuntimeEnabled`) |
| `backend/updater.ps1` | The self-updater (run detached by `CheckForUpdates`) |
| `backend/restart_steam.cmd` | `steam.exe -shutdown`, wait for it to exit (up to 90 s), start it again (the **Restart Steam** button) |
| `bin/` | `daisy-daemon.exe`, `daisy-app.exe` (installed / released; not in the repo) |
| `package.ps1` | Builds the release zip and its `.sha256` into `dist/` (git-ignored) |
| `tools/make_icon.py` | Pure-Python renderer of the Mark #2 SVG to a multi-size `daisy.ico` (used by `package.ps1`) |
| `backend/daisy_cli.lua` | Pure helpers: pick the JSON out of `--json` output, map `library` games for the frontend (art, catalog overrides), build the detached-spawn / background-job / sign-in / tasklist / taskkill commands, summarise a job's NDJSON, validate install folders and profile ids |
| `backend/catalog.json` | Optional per-game overrides (`name`, `steam_app_id`, `developer`, `art`, `hidden`); empty by default, adds no games |
| `backend/data/` | Runtime state (not shipped): `state.json` (last played, play time, running PID, jobs, the open sign-in window, installs into folders of your choosing, the remembered install folder, the account chosen per game), `library.json` (last good library, used offline), `job-<id>.jsonl` / `.err` (the running or last job's events and stderr), `avatars/` (cached account pictures), `update-status.json` / `update.log` (the self-updater). Never shipped, packaged or replaced by an update |
| `frontend/index.js` | Frontend module body (all library integration) |
| `build.mjs` | Wraps the frontend into `.millennium/Dist/index.js` in the installed Millennium's loader format (no npm deps) |
| `.millennium/Dist/index.js` | Built bundle, committed so the folder is drop-in |
| `install.ps1` | Install / enable / uninstall |

## Replace Ubisoft Connect

**Millennium → Plugins → Daisy** has a second section under the accounts list: one row, **Replace Ubisoft
Connect**, with a switch. Nobody has to open an administrator terminal for `daisy-daemon setup`.

- **What the switch shows:** whatever `daisy-daemon setup --status --json` says (`GetRuntimeStatus`, read-only, no
  administrator needed). It's on when Ubisoft's launcher `InstallDir` points at Daisy's runtime. If it's on but the
  runtime files are missing or changed, a note under it says to turn it off and on again.
- **Flipping it:** `SetRuntimeEnabled({ enabled: true | false })` starts `backend/runtime_setup.ps1` detached and
  hidden, so Steam never waits on the UAC prompt.
  - The script asks Windows to run `daisy-daemon` itself as administrator. The UAC prompt names daisy-daemon, not
    PowerShell.
  - It runs `setup --json` to turn it on, or `setup --restore --json` to turn it off, which puts the original
    `InstallDir` back. The arguments are fixed strings picked from the two allowed actions.
  - It records each step in `backend/data/runtime-job.json`: `waiting` (UAC prompt open), `running` (approved),
    `finished` with the exit code, `cancelled` (No on the UAC prompt) or `error`.
  - A cancel is recognised by Win32 error 1223, so it works in every Windows language.
- **While it runs:** the frontend polls `GetRuntimeJobStatus()` every second. The switch is disabled, and the row says
  *Waiting for administrator approval…*, then *Updating…*. Reopening the panel mid-step picks this up again.
- **Afterwards:** the switch shows the status read fresh from `setup --status`, so it moves only if the change really
  happened.
  - A declined prompt says *Administrator approval was declined. Nothing changed.*
  - A failed setup shows its exit code and points at `%LOCALAPPDATA%\daisy\daisy-daemon.log`.
  - A step still running after 20 minutes is given up.

Tests:
- In `main.lua`, with faked commands:
  - parsing `setup --status`, including a log line before the JSON, an `ok: false` answer and no JSON at all;
  - the approval → updating → done flow, and restore;
  - a declined prompt, a non-zero exit, a script error, a vanished script and a tampered job file all leave the switch
    where it was;
  - a stale outcome is wiped before each run;
  - `enabled` must be exactly `true` or `false`;
  - a daemon path containing `'`, `&`, curly quotes or `$(...)` is passed safely, and one containing `%` is refused.
- The real `runtime_setup.ps1`, with a compiled stand-in `daisy-daemon.exe` in a folder named `it's & co (x86)` and
  no UAC prompt (`DAISY_RUNTIME_SETUP_TEST=1`, tests only):
  - the exact arguments, exit codes and the `running` state;
  - the full detached spawn command run through `cmd.exe`;
  - a missing daemon, and an `-Action` other than the two allowed values;
  - cancel detection, using a constructed `Win32Exception(1223)`.

## Release packaging

```powershell
# 1. Bump "version" in plugins\millennium\plugin.json (X.Y.Z, no prefix).
.\plugins\millennium\package.ps1               # cargo build --release -j 4 (daisy-daemon, daisy-app) + node build.mjs
.\plugins\millennium\package.ps1 -SkipBuild    # package what target\release and .millennium\Dist already hold
```

This writes two files to `plugins\millennium\dist\`:

- **`daisy-v<version>.zip`** is the plugin folder, ready to unzip into `<Steam>\millennium\plugins\daisy`. It
  contains `plugin.json`, `.millennium/Dist/index.js`, `backend/` (without `backend/data/`, `backend/daisy.json` or
  temp files such as `*.tmp`, `*.old` or `*.log`), `bin/daisy-daemon.exe`, `bin/daisy-app.exe` and `daisy.ico`.
  `daisy.ico` is Mark #2 at 16–256 px, rendered from `crates/daisy-app/assets/soft-2.svg` by `tools/make_icon.py`;
  it's left out, with a warning, when Python isn't found or `-NoIcon` is passed.
- **`daisy-v<version>.zip.sha256`** contains `<lowercase sha256>  daisy-v<version>.zip`.

To publish, create a GitHub Release of **`spiiritual/daisy`** tagged **`v<version>`** (not a draft or prerelease)
and upload both files with exactly these names. Installed plugins pick it up within six hours of their next Steam
start.

## Self-update

The update source is hardcoded: `spiiritual/daisy`, in `UPDATE_REPO` in `main.lua` and `$UpdateRepo` in
`updater.ps1`. There is no setting or config file that points the plugin anywhere else. The only override,
`-TestApiUrl`, is a parameter that only the tests pass, and the updater refuses it (exit 2, nothing fetched) unless
`DAISY_UPDATER_TEST=1` is also set.

1. **Check:** when Steam starts, the frontend calls `CheckForUpdates()`, which never blocks.
   - It checks at most once every 6 hours (`update_checked_at` in `backend/data/state.json`) and runs one updater at
     a time.
   - It starts `backend/updater.ps1 -PluginDir <plugin>` detached and hidden, using the same `Start-Process` + PID /
     StartTime tracking as game jobs. Its output goes to `backend/data/update.log` / `.err`.
   - An updater still running after 15 minutes is killed.
2. **Find the release:** the updater reads `https://api.github.com/repos/spiiritual/daisy/releases/latest` over
   HTTPS, with a 10 s timeout and a 2 MB cap.
   - The tag must be strict `vX.Y.Z` and newer than `plugin.json`'s version, compared numerically (`0.10.0` >
     `0.2.0`). Equal, older, draft and prerelease releases are ignored.
   - It needs both `daisy-v<version>.zip` and `.zip.sha256`.
3. **Download:** asset URLs must be `https://github.com/spiiritual/daisy/releases/download/…`, with no `%`
   anywhere (so no encoded `..` or `/`).
   - Redirects are followed by hand, and each hop must be HTTPS on the default port to exactly `github.com`,
     `objects.githubusercontent.com` or `release-assets.githubusercontent.com` (not `raw.` or any other
     user-content host).
   - The zip is capped at 300 MB.
   - Every step (the response headers, each read of the body) must make progress within 60 s, and the whole zip
     download must finish within 12 minutes. A stalled or trickling server ends in a clean "timed out" error
     instead of a hung updater.
4. **Verify:** the zip's SHA256 must match the `.sha256` file, and the name in that file must match the zip.
   Otherwise the updater aborts before touching the plugin.
5. **Unpack to a temp folder:** every entry is checked first.
   - Refused: absolute paths, drive letters, `..` or `.` segments, reserved characters, `~` (8.3 short names such
     as `DAISY~1.JSO` could alias a protected file), device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`,
     `LPT1`–`LPT9`, with or without an extension), and anything under `backend/data/` or `backend/daisy.json`.
   - Limits: at most 5000 entries and 1 GB unpacked.
   - The unpacked `plugin.json` must say `daisy` at the tag's version.
6. **Swap:** each file is moved aside to `<file>.old` and the new one copied in, with `plugin.json` last.
   - A running `daisy-daemon.exe` / `daisy-app.exe` can't be overwritten but can be renamed, so a game in progress
     isn't interrupted.
   - If any copy fails, everything already swapped is put back.
   - `.old` files are deleted afterwards; any still locked are deleted on the next check.
   - `backend/data/` (state, library cache, avatars, jobs) and `backend/daisy.json` are never touched, and files not
     in the release are left alone.
7. **Report:** the updater writes `backend/data/update-status.json`: `checking`, then `current` (with `latest`),
   `updated` (with `version`, `from`) or `error` (with a short message).
8. **Prompt:** the frontend polls `GetUpdateStatus()` every 4 s while the updater runs.
   - Once per version, it shows Steam's own dialog **"Daisy updated to vX.Y.Z"** / *Restart Steam to finish applying
     the update.* with **Restart Steam** and **Later**.
   - **Restart Steam** runs `backend/restart_steam.cmd` detached. It runs `steam.exe -shutdown`, waits for Steam to
     exit and starts it again, which loads the new version.
   - **Later** leaves the update applied on disk; it takes effect on the next Steam start.

To check by hand without waiting, run
`powershell -ExecutionPolicy Bypass -File backend\updater.ps1 -PluginDir <Steam>\millennium\plugins\daisy`
and read `backend\data\update-status.json`.

## How it works (verified on this machine: Millennium 3.x, frontend lib 1.1.2, Steam client of Nov 2026)

**Millennium plugin format.** Millennium loads `plugins/<name>/plugin.json`, runs `backend/main.lua` in
`millennium.luavm64.exe` (LuaJIT), and injects `.millennium/Dist/index.js` into SharedJSContext. `main.lua` must
return `{ on_load, on_frontend_loaded, on_unload }`, and `on_load` must call `millennium.ready()`. Frontend calls go
through `Millennium.callServerMethod("daisy", "Fn", {kwargs})`, which calls the global Lua `Fn(kwargs_table)`. IPC
carries only booleans, strings and numbers, so every function returns a JSON string. Built-in Lua modules (from the
VM's export table): `millennium` (`ready`, `call_frontend_method`, `add_browser_js/css`, `version`, `steam_path`,
`is_plugin_enabled`, …), `utils` (`exec`, `read_file`, `write_file`, `getenv`, `get_backend_path`, …), `fs`,
`json`, `http`, `logger`, plus LuaJIT's `io`/`os`. The bundle wrapper copies what `@steambrew/ttc` emits for
Millennium's own `core` plugin: register in `window.PLUGIN_LIST`, call the module with `MILLENNIUM_API`/`SP_REACT`,
await `default()`, then `MILLENNIUM_BACKEND_IPC.postMessage(1, {pluginName})`, which triggers `on_frontend_loaded`.

**Spawning without blocking.** `utils.exec` runs `cmd.exe /c …` and reads stdout until EOF. A child that inherits
the pipe (`start /b`, `start`, `io.popen`) therefore blocks the Lua VM for the game's whole lifetime: measured 5.1 s
for a 5 s child. `Launch` uses PowerShell `Start-Process … -PassThru`, which goes through ShellExecuteEx and doesn't
inherit handles. It returns the PID in about 0.3 s. The VM is a GUI-subsystem process, so `io.popen` would also flash
console windows.

**Install / uninstall jobs.** `StartInstall` / `StartUninstall` start `daisy-daemon install|uninstall <id> … --json`
the same way, as `cmd.exe /d /s /v:off /c ""daisy-daemon.exe" … > "data\job-<id>.jsonl" 2> "data\job-<id>.err""`
through `Start-Process` (hidden; `/v:off` so a `!` in a path is just a `!`). The PowerShell script is passed as
`-EncodedCommand` (UTF-16LE, base64), and every PowerShell string literal doubles all of PowerShell's single quotes
(`'` and the curly `‘ ’ ‚ ‛`, U+2018..U+201B, which PowerShell also accepts as quotes). Install folders with `"`, `%`
or a curly quote are refused (cmd would expand `%…%` even in quotes). The call returns, in about 0.3 s, the `cmd.exe`
PID and its start time (`StartTime.ToFileTimeUtc()`, kept as a string), both saved in `state.json`.
`GetJobStatus` reads at most the first 4 KiB (for `InstallStarted`) and the last 64 KiB of the NDJSON file, so a
long download's file isn't re-read whole every second, classifies lines by their leading `"type"` and decodes only the
newest `Phase` / `Progress` / `InstallFinished` / `UninstallFinished` (plus `Warning` / `FileFailed` within that
window), skipping a torn line. The process counts as the job only while that PID is a `cmd` with exactly the saved
start time (a PowerShell `Get-Process` check, about 0.25 s, only while a job runs), so a PID that Windows has given to
another process is treated as dead and never killed. A finished event is the result; a dead process without one is a
failure with the stderr tail; a cancelled one is `cancelled`. `CancelJob` checks the process again, then runs
`taskkill /T /F` on that PID: daisy-daemon's `.part` files stay, and the next `StartInstall` into the same folder
(`GetInstallDefaults` offers it again) resumes from them. daisy-daemon can't register an install in HKLM without
elevation (a `Warning`), so the plugin keeps its own record (`installed`, `install_dir`, `exe` = folder + `start_exe`
from the backend's cached library, never from the frontend) and merges it into `GetLibrary`; `Launch` passes `--exe`
for such installs, `StartUninstall` and `StartUpdate` pass `--dir`, and `library` gets `--install "<id>=<dir>"` for
each of them.

**Updates.** `library --json` compares each install's `uplay_install.state` (`manifest_sha1`, case-insensitively)
with the owned list's latest manifest (`OwnedGame.21`) and reports `latest_manifest`, `installed_manifest` and
`update_available` (also true when an update was interrupted: `downloading_sha1` still set; never claimed without a
state file or a latest id). Such a game shows Steam's own **Update Required** (`EDisplayStatus` 20): the blue UPDATE
button and "UPDATE REQUIRED" (the details line and bar are blanked, since there is no native download behind them).
UPDATE calls `SteamClient.Downloads.ResumeAppUpdate(appid, "0")` (checked in the client), which for a Daisy id runs
`StartUpdate`: `daisy-daemon update <id> [--dir <dir>] [--account <profile_id>] --json` through the same job runner
(PID + start time, bounded tail read). While it runs the game is UPDATING (6) with PAUSE and the same
Starting Download / Validating / "42% Complete" / Finalizing line and bar; PAUSE offers to stop the update (UPDATE
resumes it). On `InstallFinished { ok: true }` the game stays installed, `update_available` is cleared (also in the
cached library) and it is back to PLAY.

**Ubisoft accounts (Millennium settings).** Account management lives in Millennium's own settings sidebar, not on
game pages. Millennium 3.6's loader stores what a plugin's default export resolves to in
`window.MILLENNIUM_SIDEBAR_NAVIGATION_PANELS[<plugin name>]` when it has `content` and `icon`; the desktop sidebar's
**Plugin Settings** list then marks the plugin configurable, and selecting it renders `content` under `titleView` (the
Plugins page also marks it configurable). Daisy's default export returns `{ title, titleView, icon, content }`, the
content being **Ubisoft accounts**: the stored accounts (`accounts --json`) as one Steam-friends-style list laid out
for the narrow sidebar (its own markup, not Steam's wide `Field` / `DialogButton`). Each account is one ~48px row: its
square Ubisoft avatar, its name (ellipsis; a gold "Default" line under it on the default account), then two fixed 28×28
icon buttons: ★ **Set as default** (`accounts default <profile_id>`; filled gold on the default account) and the red
🗑 **Remove account** (`accounts remove <profile_id>`, after Steam's confirm dialog). Below the list, **Add Ubisoft
account**: `AddAccount` starts `daisy-daemon login` detached (its WebView2
sign-in window, visible; PID + start time recorded) and returns at once; the panel polls `GetLoginStatus` until the
window closes, reports the new account(s) and reloads the library. Every profile id is checked before it reaches a
command line: ASCII letters, digits and `-` only, not starting with `-`, at most 64 characters, and it must be a stored
account.

**Avatars.** `GetAvatar` fetches `https://ubisoft-avatars.akamaized.net/<profile_id>/default_146_146.png` (public;
a profile without a picture of its own gets Ubisoft's default one) with PowerShell (8 s timeout, PNG / JPEG only, at most
1 MB) and keeps it as a `data:` URL in `backend/data/avatars/<profile_id>.txt`, the fetch time in `avatars/index.json`.
A saved picture is served from disk for 7 days without any download; "no picture" (a 4xx answer, or not an image) is
remembered for a day; offline, the last copy is served whatever its age and the CDN isn't tried again for 10 minutes.
The frontend asks once per session, so reopening the sidebar costs nothing. Without a picture the card shows the
account's initial on a square tile.

**Per-game account.** On a Daisy game's page, only when two or more stored accounts own the game, Daisy puts an
"`<account>` ▾" button at the start of the gear / info / favourite row. It takes the gear's own classes, so Steam's
32 px height, slate fill and hover apply. It opens a menu drawn with Steam's context-menu look (inline: Steam's desktop
menus are separate popup windows whose classes don't paint in the page) listing only the owning accounts, with a check
on the one in use; picking one relabels the button at once, saves it per product (`SetGameAccount` →
`products[id].account` in `state.json`) and closes the menu (Esc or a click elsewhere closes it too). With one owner
the page is left exactly as Steam draws it. `Launch`, `StartInstall` and `StartUpdate` pass `--account <profile_id>`:
the chosen account, else the only owner, else the default account if it owns the game, else the first owner (none when
no stored account owns it, and daisy-daemon decides as before). Removing an account clears the games set to it.

**Where the games come from.** `GetLibrary` runs `daisy-daemon library --json` and `accounts --json` (one line of
JSON each, non-ASCII escaped). `library` signs each stored account in from its remember-me ticket, opens demux
`ownership_service` and reads the `InitializeRsp` owned-games list (413 entries on the test account), then keeps a
product only if its configuration YAML has `root.start_game`, it isn't `is_ulc`/`is_dlc`, its product type
(`OwnedGame.8`) is a game, the account owns it (`OwnedGame.20`), and its name isn't a test server / beta /
soundtrack. On the test account that leaves Siege (635), UNO (3352) and a Steam copy of Watch_Dogs 2 (3619). A
Steam copy (`third_party_platform: Steam`, e.g. Siege's 1843) is folded into its owned Ubisoft edition through
`override_uplayid`, which is also where Siege's `steam_app_id` comes from. Other Steam ids come from a small table in
daisy-daemon (`library::STEAM_APP_IDS`) or `catalog.json`. Each game carries `product_id`, `name`, `owned`,
`installed`, `install_dir`, `exe`, `start_exe` (the executable relative to the install folder), `app_id`,
`steam_app_id`, `platform`, `accounts` (owning profile ids), `latest_manifest` / `installed_manifest` /
`update_available` (see Updates), `publisher`, `brand` and the Ubisoft CDN images (`icon_image`, `thumb_image`, `logo_image`, `background_image`). An
account that can't be signed in is reported in `errors` (and Millennium's log) while the others still count. The
last good answer is cached in `backend/data/library.json` for when daisy-daemon can't reach Ubisoft. `library` takes
1–2 s per account, and Millennium's `utils.exec` blocks the backend meanwhile; it runs once per frontend start.

**Deduplication.** Before adding a game, the frontend looks its `steam_app_id` up in `appStore.m_mapApps`. If Steam
has that app and `BIsOwned()` (or `BIsOwnedByAnotherUser()`, family sharing) says so, no Daisy entry is made: the
person sees their real Steam copy only. The check runs again 20 s after start, in case Steam's library was still
loading. `window.__DAISY.deduped` lists what was skipped.

**Library entries.** The library is MobX-derived from `appStore.m_mapApps` (appid → `CAppOverview`). The plugin
creates instances of Steam's own overview class (taken from an existing entry) under synthetic app ids
`0x7A000000 + product id` (UNO → `2046823704`). That range is far above real app ids and below the 2^31 range that
non-Steam shortcuts use. `allApps` → All games / Installed / type collections / search pick them up with no further
work. State comes from `per_client_data[].display_status` (`11` ReadyToLaunch, `9` ReadyToInstall, `4` Running,
`1` Launching, `7` Downloading, `3` Installing, `2` Uninstalling; checked one by one on the details page) and
`status_percentage` (the list's "<game> – 42%"). Overviews aren't observable, so each change replaces the map entry, the same way Steam's own
`UpdateAppOverview` does.

**Details page.** `/library/app/<id>` gets its data from `SteamClient.Apps.RegisterForAppDetails(appid, cb)`. The
plugin answers that call itself with a complete details object. The page reads keys unconditionally:
a missing `vecChildConfigApps` crashes it, and an empty `strOwnerSteamID` throws in `Long.fromString`.

**Actions.** The native buttons call `SteamClient.Apps.RunGame(gameid, "", -1, 100)` (PLAY),
`SteamClient.Apps.TerminateApp` (STOP, after Steam's own "Exit game?" dialog),
`SteamClient.Installs.OpenInstallWizard([appid], "0")` (INSTALL) and `…OpenUninstallWizard` (Uninstall). These
`SteamClient` methods are writable. The plugin wraps every function in `Apps`, `Installs`, `Screenshots`,
`Downloads`, `Stats`, `GameRecording` and `Cloud`. When the first argument is a synthetic id, the call is handled in
JS and never reaches the native client. This is required: once the native client sees an unknown app id (for example
from `GetLaunchOptionsForApp` when PLAY is clicked), it sends `removed_appid` for it about 11 times per second until
Steam restarts. The plugin also guards `m_mapApps.delete`/`set` for its own ids.

**Steam counterpart (`steam_app_id`).** The same game's real Steam app id (UNO → `470220`), from `library` or a
`catalog.json` override (the old key `steam_art_appid` is still read there). Games without one use Ubisoft's own
images from their configuration (capsule ← `thumb_image`, hero ← `background_image`, logo, icon). The synthetic id stays the identity
for ownership, launch, install and stats; the Steam id is used only for things Steam shows *about* the game:
- **Artwork.** Every library image URL goes through one builder, `B7.BuildLibraryAssetURL(appid, file, t)`. For
  synthetic ids, the plugin returns catalog URLs (`art.capsule/hero/logo/header`) or that file from the Steam app.
  Icons come from `ICommunityService/GetApps` (the community icon hash), cached in localStorage.
- **Links.** The details-page links (Store Page, DLC, Points Shop, Community Hub, Discussions, Guides, Workshop,
  Market, Support) are built by `B7.BuildStoreAppURL` / `BuildStoreAppDlcURL` / `BuildAppPointsShopURL` and
  `B7.BuildSteamURL(name, appid)` (`steam://url/<name>/<appid>`), which resolves through `B7.ResolveURL`. The plugin
  wraps all five and swaps a synthetic id argument for the Steam id, and `SteamClient.URL.ExecuteSteamURL` rewrites
  any synthetic id left in a URL path or query. Verified: Store Page →
  `store.steampowered.com/app/470220`, Community Hub → `steamcommunity.com/app/470220/` ("Steam Community :: UNO").
  Without a Steam counterpart the links fall back to Ubisoft: Store/DLC/Points Shop → Ubisoft Store search, Support →
  `ubisoft.com/help`, community pages → ubisoft.com search.
- **Page data.** The Activity feed and news (`appActivityStore`: `GetAppActivity`, `FetchLatestActivity*`,
  `RequestRestoreActivity`, `FetchActivityHistory`), partner events (`InternalLoadAdjacentPartnerEvents`), and the
  developer/publisher, description and spotlight data (`appDetailsStore`: `GetAssociations`, `GetDescriptions`,
  `GetAppDetailsSpotlight`, `GetAjaxLibraryAppDetails` and their `Request*` loaders) are queried with the Steam id. UNO's
  page shows the real UNO news ("Major Update"), friends' UNO activity, and "Ubisoft Entertainment" as developer.
- **Not aliased, on purpose:** `RegisterForAppDetails`, achievements, cloud, screenshots, game recording, launch
  options, install/uninstall. These stay on the synthetic id so the plugin keeps answering them and the native
  client never sees the synthetic id.

## What is native, what isn't (trade-offs)

Native, unmodified Steam UI: list row and icon, status text (Running), All / Installed / search / sort, details
page layout, PLAY / STOP / INSTALL buttons, the exit-game confirmation, Last played / Play time, notes, favourites,
the Home shelves.

Workarounds and limitations:
- **Steam services don't know these apps.** The client, CM and Steam Web see nothing: no Steam playtime, friends
  "playing UNO", achievements, cloud, overlay, Steam Input configs, screenshots attributed to the game, or Remote
  Play. Play time and last played are the plugin's own (`backend/data/state.json`), measured while
  `daisy-daemon run` is alive.
- **Borrowed Steam data is the Steam game's, not yours.** With `steam_app_id`, the Activity feed, news, trading
  cards panel, reviews and friends' activity are those of the Steam app (UNO on Steam), and Points Shop / Market /
  Community Hub are its pages. That is what makes the page look native, but your Ubisoft play doesn't appear in
  any of it, and owning the Steam app isn't implied. Games without a Steam counterpart get the Ubisoft fallbacks
  above. The links still exist in the nav; hiding the ones that don't apply needs a React patch.
- **Collections:** adding a synthetic game to a user collection writes its fake app id into Steam's cloud-synced
  collections. That's harmless but visible on other machines, where it won't resolve. Not handled yet.
- **Context menu (Manage → Uninstall, Properties).** Uninstall is routed (`OpenUninstallWizard` → the uninstall
  dialog, checked by calling it directly). The right-click/gear menu could not be driven from CDP, so its other items
  haven't been checked for synthetic apps. Properties will show mostly empty native panels.
- **Launching state:** Steam's "Launching…" progress comes from native game actions. Here the button goes straight
  to STOP once `daisy-daemon` has started (about 0.3 s).
- **STOP** kills the `run` process tree (`taskkill /T /F`). A game that the Ubisoft game starter reparents may
  survive.
- **Download progress** lives on the game's page and in the list only. On the page, Steam's status block normally
  reads the native download overview; its class (exported, found by `GetProgressBarPct` + `GetDetailsText`) is
  patched so that, for a Daisy job only, it shows the job's percentage in Steam's own words (`#Downloads_State_PercentComplete`
  → "42% Complete"; "Starting Download" / "Validating" / "Finalizing" / "Installing" around it; no line while
  UNINSTALLING, as for a native uninstall). **PAUSE** calls
  `SteamClient.Downloads.EnableAllDownloads(false)`, which would pause every Steam download. On the page of a game
  Daisy is downloading, the plugin answers it with the stop dialog and the call never reaches the client. Elsewhere,
  it passes through. Steam's bottom **Downloads bar and Downloads page are left alone**: they show the native
  client's queue (`downloadsStore` overview and items, pushed by the client). A fake entry there would fight those
  updates, and the queue's actions would target an app the client doesn't know.
- **Install** needs a game the account owns (daisy-daemon checks with Ubisoft). A Steam copy whose Ubisoft edition
  isn't owned (`platform: "steam"`) and that this Steam account doesn't own either can't be installed through Daisy.
- **Uninstall** of a game installed by the Ubisoft launcher lets daisy-daemon find it in the registry; it removes
  the files the install's manifest lists and keeps everything else (saves, configs). The registry entries stay when
  Steam isn't elevated; the plugin then shows the game as not installed once its executable is gone.
- **Library filter:** the owned-games fields `library` relies on (`OwnedGame.7`/`8`/`13`/`20`) were identified by
  correlating the capture and one live list with the configurations, not from a schema. A game that appears with
  `start_game` but a different product type or without field 20 would be missing; `daisy-daemon library` (text) and
  the trace log (`library: skipped`, with the reason) show why. Steam ids for Ubisoft editions come from a short
  table; anything else without one gets Ubisoft art and Ubisoft links, and isn't deduplicated.
- **Ubisoft images** (no Steam counterpart): the configuration's images aren't Steam's sizes (the capsule is a
  landscape thumbnail), so they are cropped in Steam's layouts.
- **Fragility:** the integration depends on minified Steam internals (`appStore`, `appDetailsStore`,
  `collectionStore` globals, the URL builder's method names, the details object's keys). These have been stable
  for years but can change with any client update. Big Picture mode uses the same stores but is untested.
- **Testing note:** if the native client has already seen a synthetic id (only possible without this plugin's
  interception), the removal spam lasts until Steam restarts. The plugin hides it (the delete guard), but restart
  Steam before judging CPU use.
