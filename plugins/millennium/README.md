# Daisy — Millennium plugin (prototype)

Puts Ubisoft games into Steam's own library as **native-looking entries**, not `shortcuts.vdf` non-Steam
shortcuts. They get Steam's list row and icon, its details page (hero, logo, PLAY / INSTALL / STOP), its "Running"
state, last-played and play-time stats, search, the All / Installed filters, and its exit-game dialog. PLAY runs
`daisy-daemon run <product id>`.

Prototype scope: UNO (product `3352`, installed → PLAY) and one owned-but-not-installed placeholder (Assassin's
Creed Unity, `720` → INSTALL, which shows a "not implemented yet" dialog).

## Install and test

```powershell
cargo build -p daisy-daemon                    # or --release; install.ps1 prefers target\release
.\plugins\millennium\install.ps1               # builds the frontend, copies to <Steam>\millennium\plugins\daisy,
                                               # writes backend\daisy.json with the daisy-daemon path
```

Then in Steam open **Millennium → Plugins**, enable **Daisy**, and let Steam reload. Alternatively, close Steam and
run `install.ps1 -Enable`, then start Steam. Millennium rewrites `config.json` on exit, so the script refuses to
edit it while Steam runs. To remove the plugin, run `install.ps1 -Uninstall`.

What to check:
1. **Library → All games**: **UNO** (with icon) and **Assassin's Creed Unity** (greyed, not installed). UNO also
   appears under the *Installed* filter.
2. Open UNO: native hero, logo and a green **PLAY**. Click it: `daisy-daemon run 3352` starts detached, the button
   turns into **STOP**, and the list shows *UNO – Running*. When the game exits (or you STOP → Confirm), the page
   returns to PLAY and shows **Last played / Play time**.
3. On UNO's page, click **Store Page**, **Community Hub**, **Discussions**, **Guides** and **Support**. Each opens
   the real UNO page on Steam (app `470220`), not a dead synthetic id. The Activity section shows UNO's real news.
4. Open Assassin's Creed Unity and click the blue **INSTALL**. A Steam dialog appears: "Installing … is not
   implemented yet."
5. Logs: Millennium's plugin log for `daisy` (backend), and the SharedJSContext console (`[daisy]` lines) at
   `http://127.0.0.1:8080` when CEF debugging is enabled. `window.__DAISY` holds the live instance
   (`games`, `refresh()`, `keptAway`).

Tests: `python -m pip install lupa` then `python plugins/millennium/tests/test_backend.py` (the backend runs under
LuaJIT with Millennium's modules mocked). Set `DAISY_DAEMON=<path to daisy-daemon.exe>` to also run it against the
real daemon: `games`, `accounts`, and a detached `run 999999`, which exits immediately without starting anything.

## Layout

| Path | What it is |
|---|---|
| `plugin.json` | Millennium manifest (`backendType: "lua"`; Millennium 3.x dropped Python backends) |
| `backend/main.lua` | Exported functions `GetLibrary`, `Launch`, `GetStatus`, `Stop`, `Install`, `Uninstall`, `Log`; lifecycle `on_load` → `millennium.ready()` |
| `backend/daisy_cli.lua` | Pure helpers: parse `games` / `accounts` output, build the detached-spawn / tasklist / taskkill commands, merge with the catalog |
| `backend/catalog.json` | Prototype metadata per product id (name, `owned`, `steam_app_id`, optional `art`) |
| `frontend/index.js` | Frontend module body (all library integration) |
| `build.mjs` | Wraps the frontend into `.millennium/Dist/index.js` in the installed Millennium's loader format (no npm deps) |
| `.millennium/Dist/index.js` | Built bundle, committed so the folder is drop-in |
| `install.ps1` | Install / enable / uninstall |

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

**Library entries.** The library is MobX-derived from `appStore.m_mapApps` (appid → `CAppOverview`). The plugin
creates instances of Steam's own overview class (taken from an existing entry) under synthetic app ids
`0x7A000000 + product id` (UNO → `2046823704`). That range is far above real app ids and below the 2^31 range that
non-Steam shortcuts use. `allApps` → All games / Installed / type collections / search pick them up with no further
work. State comes from `per_client_data[].display_status` (`11` ReadyToLaunch, `9` ReadyToInstall, `4` Running,
`1` Launching). Overviews aren't observable, so each change replaces the map entry, the same way Steam's own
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

**Steam counterpart (`steam_app_id`).** A catalog entry can name the same game's real Steam app id (UNO →
`470220`, AC Unity → `289650`; the old key `steam_art_appid` is still read). The synthetic id stays the identity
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
- **Context menu (Manage → Uninstall, Properties).** Uninstall is routed (`OpenUninstallWizard` → backend stub,
  checked by calling it directly). The right-click/gear menu could not be driven from CDP, so its other items
  haven't been checked for synthetic apps. Properties will show mostly empty native panels.
- **Launching state:** Steam's "Launching…" progress comes from native game actions. Here the button goes straight
  to STOP once `daisy-daemon` has started (about 0.3 s).
- **STOP** kills the `run` process tree (`taskkill /T /F`). A game that the Ubisoft game starter reparents may
  survive.
- **Install / Uninstall** are stubs: daisy-daemon has no download or uninstall yet.
- **Data source:** `daisy-daemon games` / `accounts` print human-readable text, which `daisy_cli.lua` parses. A
  `--json` flag and an owned-games list (ownership service) in daisy-daemon would replace both the parsing and
  `catalog.json`. Art should then come from the Ubisoft product configuration instead of borrowed Steam art.
- **Fragility:** the integration depends on minified Steam internals (`appStore`, `appDetailsStore`,
  `collectionStore` globals, the URL builder's method names, the details object's keys). These have been stable
  for years but can change with any client update. Big Picture mode uses the same stores but is untested.
- **Testing note:** if the native client has already seen a synthetic id (only possible without this plugin's
  interception), the removal spam lasts until Steam restarts. The plugin hides it (the delete guard), but restart
  Steam before judging CPU use.
