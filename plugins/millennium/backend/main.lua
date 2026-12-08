-- Daisy Millennium plugin: Lua backend.
--
-- Talks to daisy-daemon through its command line (`library --json`, `accounts --json|default|remove`, `run`,
-- `install` / `update` / `uninstall --json` as background jobs, `login` as a detached sign-in window, `setup`) and keeps
-- its own state in backend/data/ (state.json: last played, playtime, tracked PIDs, our installs, the install root,
-- the account per game; library.json: the last library). It also keeps itself up to date from GitHub releases
-- (updater.ps1). backend/data/ is the user's: nothing here or in an update ever replaces it.
--
-- Every exported function returns a JSON string (Millennium's IPC carries only booleans, strings and numbers);
-- frontend calls arrive as one table of named arguments.

local millennium = require("millennium")
local utils      = require("utils")
local fs         = require("fs")
local json       = require("json")
local m_logger   = require("logger")
local cli        = require("daisy_cli")
-- CreateProcessW / GetProcessTimes through LuaJIT's FFI when there is one; else PowerShell (see win32.lua).
local win32 = (function()
    local okw, m = pcall(require, "win32")
    return okw and type(m) == "table" and m.available and m or nil
end)()

local LITE_MARKER = "UPC-LITE-MARKER-v1"
local NO_DAEMON = "daisy-daemon not found (set daemon_path in backend/daisy.json)"
local JOB_PROCESS = "cmd" -- what job_spawn_command starts

local function log(msg)  m_logger:info("[daisy] " .. tostring(msg)) end
local function warn(msg) m_logger:warn("[daisy] " .. tostring(msg)) end

local function encode(v)
    local okj, s = pcall(json.encode, v)
    if okj then return s end
    warn("json encode failed: " .. tostring(s))
    return '{"ok":false,"error":"serialization error"}'
end

local function ok(t) t = t or {}; t.ok = true; return encode(t) end
local function err(msg) return encode({ ok = false, error = tostring(msg) }) end

-- ── Files ────────────────────────────────────────────────────────────────────────────────────────────────────────

local backend_dir = nil
local function backend_path(...)
    if not backend_dir then
        local p = utils.get_backend_path and utils.get_backend_path() or ""
        if p == nil or p == "" then p = fs.current_path() end
        backend_dir = fs.absolute(p)
    end
    return fs.join(backend_dir, ...)
end

--- backend/data/<name>, creating backend/data if needed.
local function data_path(name)
    local d = backend_path("data")
    if not fs.exists(d) then fs.create_directories(d) end
    return fs.join(d, name)
end

local function read_text(path)
    if not fs.exists(path) then return "" end
    local okr, text = pcall(utils.read_file, path)
    return (okr and type(text) == "string") and text or ""
end

local function read_json(path)
    local text = read_text(path)
    if text == "" then return nil end
    local okd, data = pcall(json.decode, text)
    if okd then return data end
    warn("bad JSON in " .. path .. ": " .. tostring(data))
    return nil
end

local function write_json(path, data)
    local dir = cli.dirname(path)
    if dir ~= "" and not fs.exists(dir) then fs.create_directories(dir) end
    utils.write_file(path, encode(data))
end

--- The plugin's own folder (plugin.json, backend\, bin\, .millennium\).
local function plugin_dir() return cli.dirname(backend_path()) end

--- backend\<name> if it exists, else nil and an error.
local function backend_script(name)
    local p = backend_path(name)
    if fs.exists(p) then return p end
    return nil, "backend\\" .. name .. " is missing"
end

-- ── Processes ────────────────────────────────────────────────────────────────────────────────────────────────────

--- stdout of `cmd` (cmd.exe /c, hidden window), or "" on failure.
local function capture(cmd)
    local okx, out = pcall(utils.exec, cmd)
    if not okx then
        warn("exec failed: " .. tostring(out))
        return ""
    end
    if type(out) == "table" then out = out.output or out.stdout or "" end
    return type(out) == "string" and out or ""
end

--- Start a detached process with the cli command builder `build(...)`: { pid, start, started }, or nil and why not.
local function spawn(what, build, ...)
    local okc, cmd = pcall(build, ...)
    if not okc then return nil, "a path contains a character cmd.exe can't take (\" % or a control character)" end
    local text = capture(cmd)
    local pid, start = cli.parse_pid_start(text)
    if not pid then
        warn(what .. ": no PID from Start-Process: " .. text)
        return nil, "could not start " .. what
    end
    -- With the FFI, record the creation time exactly as the FFI check reads it (PowerShell's goes through local time).
    local _, exact = nil, nil
    if win32 then _, exact = win32.process_info(pid) end
    log(("%s: started, pid %d"):format(what, pid))
    return { pid = pid, start = exact or start, started = os.time() }
end

--- Start `exe args...` detached with no shell at all: CreateProcessW when the FFI is there (~1 ms), else PowerShell.
local function spawn_exe(what, exe, args, visible)
    if win32 then
        local pid, start = win32.spawn(exe, args, visible)
        if pid then
            log(("%s: started, pid %d"):format(what, pid))
            return { pid = pid, start = start, started = os.time() }
        end
        log(what .. ": " .. tostring(start) .. "; starting it through PowerShell")
    end
    return spawn(what, cli.spawn_command, exe, args, visible)
end

--- Whether `p` ({ pid, start }) is still the process we spawned: same PID, named `name`, same start time. A PID
--- Windows has since given to another process is dead to us and never killed.
local function alive(p, name)
    if type(p) ~= "table" or not p.pid or type(p.start) ~= "string" or p.start == "" then return false end
    if win32 then return win32.process_is(p.pid, name or JOB_PROCESS, p.start) end
    return cli.process_is(capture(cli.process_check_command(p.pid)), name or JOB_PROCESS, p.start)
end

--- alive(), but a process running longer than `limit` seconds is killed (if still ours): returns running, timed_out.
local function alive_within(p, name, limit)
    if not alive(p, name) then return false, false end
    if os.time() - (tonumber(p.started) or 0) < limit then return true, false end
    if alive(p, name) then capture(cli.taskkill_command(p.pid)) end
    return false, true
end

-- ── daisy-daemon ─────────────────────────────────────────────────────────────────────────────────────────────────

local daemon_cache = nil

--- The daisy-daemon executable: the plugin's bin\daisy-daemon.exe, else (development) backend/daisy.json
--- `daemon_path`, %DAISY_DAEMON%, %LOCALAPPDATA%\daisy\daisy-daemon.exe, or a Daisy build of the launcher's upc.exe.
local function daemon_path()
    if daemon_cache and fs.exists(daemon_cache) then return daemon_cache end
    local candidates = { fs.join(plugin_dir(), "bin", "daisy-daemon.exe") }
    local cfg = read_json(backend_path("daisy.json"))
    if cfg and type(cfg.daemon_path) == "string" and cfg.daemon_path ~= "" then candidates[#candidates + 1] = cfg.daemon_path end
    local env = utils.getenv("DAISY_DAEMON")
    if env and env ~= "" then candidates[#candidates + 1] = env end
    local lad = utils.getenv("LOCALAPPDATA")
    if lad and lad ~= "" then candidates[#candidates + 1] = fs.join(lad, "daisy", "daisy-daemon.exe") end
    for _, p in ipairs(candidates) do
        if fs.exists(p) then daemon_cache = p; return p end
    end
    local upc = fs.join(utils.getenv("ProgramFiles(x86)") or "C:\\Program Files (x86)", "Ubisoft", "Ubisoft Game Launcher", "upc.exe")
    if fs.exists(upc) and read_text(upc):find(LITE_MARKER, 1, true) then daemon_cache = upc; return upc end
    return nil
end

local function daemon(args_string)
    local exe = daemon_path()
    if not exe then return nil, NO_DAEMON end
    -- `cmd /c ""exe" args"`: the outer quotes keep cmd from mangling a quoted path with spaces.
    return capture('"' .. cli.cmd_quote(exe) .. " " .. args_string .. '"'), nil
end

--- `daisy-daemon <args>` parsed as JSON, or nil and why not.
local function daemon_json(args)
    local out, e = daemon(args)
    if not out then return nil, e end
    local payload = cli.json_payload(out)
    if not payload then return nil, "no JSON from `" .. args .. "`: " .. out:sub(1, 200) end
    local okd, data = pcall(json.decode, payload)
    if not okd then return nil, "bad JSON from `" .. args .. "`: " .. tostring(data) end
    return data, nil
end

-- ── State ────────────────────────────────────────────────────────────────────────────────────────────────────────

local state = nil

local function load_state()
    if state then return state end
    state = read_json(backend_path("data", "state.json")) or {}
    state.products = state.products or {}
    return state
end

local function save_state() write_json(backend_path("data", "state.json"), state) end

local function product_state(id)
    local s, key = load_state(), tostring(id)
    s.products[key] = s.products[key] or {}
    return s.products[key]
end

--- A frontend call's arguments as a table. Millennium 3.6.3 doesn't hand a Lua backend the object given to
--- `Millennium.callServerMethod`: it passes the object's values as positional arguments, in the sorted (byte) order of
--- its keys, whatever their order in JS. `{ product_id, name }` arrives as `(name, product_id)`, and `{ enabled = true }`
--- arrives as `(true)`. `names` are the method's keys in that sorted order. A single table argument (the tests, or
--- another Millennium) is the object itself; a key it lacks is also looked up by position.
local function call_args(names, ...)
    for i = 2, #names do assert(names[i - 1] < names[i], "call_args: names must be sorted") end
    local n, first = select("#", ...), ...
    local t = {}
    if n == 1 and type(first) == "table" then
        for k, v in pairs(first) do t[k] = v end
        for i, name in ipairs(names) do
            if t[name] == nil then t[name] = first[i] end
        end
        return t
    end
    for i, name in ipairs(names) do t[name] = (select(i, ...)) end
    return t
end

--- true / false (or "true" / "false", should a bridge turn booleans into strings); nil for anything else.
local function bool_arg(v)
    if v == true or v == "true" then return true end
    if v == false or v == "false" then return false end
    return nil
end

local function product_arg(args)
    local id = args
    if type(args) == "table" then id = args.product_id or args.productId or args[1] end
    id = tonumber(id)
    if not id or id <= 0 or id ~= math.floor(id) then return nil end
    return id
end

--- Is the game's `run` (ps.pid/start) still alive? Once it has exited: clears it and books the session's playtime.
local function refresh_running(id, ps)
    if not ps.pid then return false end
    if alive(ps, cli.process_name(daemon_path() or "daisy-daemon.exe")) then return true end
    if ps.started then
        ps.playtime_minutes = (ps.playtime_minutes or 0) + math.max(math.floor((os.time() - ps.started) / 60 + 0.5), 0)
    end
    log(("product %s: run (pid %s) has exited"):format(tostring(id), tostring(ps.pid)))
    ps.pid, ps.start, ps.started = nil, nil, nil
    save_state()
    return false
end

-- ── Library ──────────────────────────────────────────────────────────────────────────────────────────────────────

local function library_cache() return backend_path("data", "library.json") end

local job_status -- (defined with the jobs below)

--- `--install "<id>=<dir>"` for every install this plugin made into a folder the registry doesn't know, so
--- daisy-daemon lists them as installed and checks them for updates.
local function tracked_install_args()
    local found = {}
    for key, ps in pairs(load_state().products) do
        local id = product_arg(key)
        local dir = ps.installed and type(ps.install_dir) == "string" and cli.install_dir(ps.install_dir) or nil
        if id and dir then found[#found + 1] = { id = id, dir = dir } end
    end
    table.sort(found, function(a, b) return a.id < b.id end)
    local parts = {}
    for _, t in ipairs(found) do parts[#parts + 1] = "--install " .. cli.cmd_quote(("%d=%s"):format(t.id, t.dir)) end
    return table.concat(parts, " ")
end

--- `library --json` (owned + installed games; signs every account in, so it is slow). The last good answer is cached
--- in library.json for when the daemon can't answer; without `library` (an older daemon), `games --json`.
local function fetch_library()
    local installs = tracked_install_args()
    local lib, e = daemon_json(installs ~= "" and ("library " .. installs .. " --json") or "library --json")
    if installs ~= "" and not (type(lib) == "table" and type(lib.games) == "table") then
        lib, e = daemon_json("library --json") -- a daisy-daemon without `--install`
    end
    if type(lib) == "table" and type(lib.games) == "table" then
        for _, f in ipairs(lib.errors or {}) do
            warn(("library: account %s skipped: %s"):format(tostring(f.display_name), tostring(f.error)))
        end
        write_json(library_cache(), { games = lib.games, fetched = os.time() })
        return lib.games, lib.errors or {}, nil
    end
    warn("library --json failed: " .. tostring(e))
    local cached = read_json(library_cache())
    if cached and type(cached.games) == "table" then
        log("using the cached library from " .. tostring(cached.fetched))
        return cached.games, {}, "cached"
    end
    local installed = daemon_json("games --json")
    return cli.installed_as_library(type(installed) == "table" and installed or {}), {}, "installed only"
end

--- The game `id` in library.json (and the whole cache), or nil.
local function cached_game(id)
    local cached = read_json(library_cache())
    for _, g in ipairs((cached and cached.games) or {}) do
        if tonumber(g.product_id) == id then return g, cached end
    end
    return nil, cached
end

-- ── Accounts ─────────────────────────────────────────────────────────────────────────────────────────────────────
--
-- Every profile id that reaches a command line passes cli.profile_id_ok (letters, digits, `-`) and is a stored account.

-- The last account list. Launch / StartInstall / StartUpdate read it (`list_accounts(true)`); every uncached read
-- refreshes it; AddAccount and Set Default / Remove drop it.
local accounts_cache = nil

local function copy_accounts(list)
    local out = {}
    for i, a in ipairs(list) do out[i] = { profile_id = a.profile_id, display_name = a.display_name, default = a.default } end
    return out
end

--- The stored accounts ({ profile_id, display_name, default }), or nil and why not. `cached`: the last list if any.
local function list_accounts(cached)
    -- While a sign-in window is open an account can appear at any moment, so ask daisy-daemon then.
    if cached and accounts_cache and not load_state().login then return copy_accounts(accounts_cache) end
    local a, e = daemon_json("accounts --json")
    if type(a) ~= "table" then return nil, e or "daisy-daemon gave no account list" end
    local out = {}
    for _, acct in ipairs(a) do
        if type(acct) == "table" and cli.profile_id_ok(acct.profile_id) then
            out[#out + 1] = { profile_id = acct.profile_id, default = acct.default and true or false,
                display_name = tostring(acct.display_name or acct.username or acct.profile_id) }
        end
    end
    accounts_cache = copy_accounts(out)
    return out
end

local function find_account(accounts, profile_id)
    for _, a in ipairs(accounts or {}) do
        if a.profile_id == profile_id then return a end
    end
    return nil
end

--- The profile id in a frontend call's arguments, if it is a well-formed one.
local function profile_arg(args)
    local p = args
    if type(args) == "table" then p = args.profile_id or args.profileId end
    return cli.profile_id_ok(p) and p or nil
end

--- The account for game `g`: among stored accounts that own it, the one chosen (ps.account), else the only owner,
--- else the default, else the first. nil when none does (daisy-daemon then picks).
local function account_for(g, ps, accounts)
    local owners, owned = {}, {}
    for _, p in ipairs((g and g.accounts) or {}) do
        if cli.profile_id_ok(p) and (accounts == nil or find_account(accounts, p)) then owners[#owners + 1] = p; owned[p] = true end
    end
    if #owners == 0 then return nil end
    if ps.account and owned[ps.account] then return ps.account end
    if #owners == 1 then return owners[1] end
    for _, a in ipairs(accounts or {}) do
        if a.default and owned[a.profile_id] then return a.profile_id end
    end
    return owners[1]
end

--- Appends `--account <profile_id>` for game `id` to `cmd` when some stored account owns it.
local function add_account_arg(cmd, id, ps)
    local acct = account_for(cached_game(id), ps, list_accounts(true))
    if acct and cli.profile_id_ok(acct) then
        cmd[#cmd + 1] = "--account"; cmd[#cmd + 1] = acct
    end
end

-- ── The Steam user, and the account per Steam-owned game ─────────────────────────────────────────────────────────
--
-- A Ubisoft game the user also owns on Steam (Siege: Steam 359550 = Ubisoft 1843) isn't added to the library; Steam
-- starts it, and daisy-daemon's `listen` signs it in. When 2+ stored accounts own it, the frontend shows the account
-- picker on Steam's own page, and the choice goes to `accounts prefer` (per Steam user: `--steam-id`).

local frontend_steam_id = nil -- what the frontend reported this session (App.m_CurrentUser.strSteamID)

--- The Steam user's SteamID64, or nil (callers then leave `--steam-id` out): the frontend's, else the most recent
--- user in <Steam>\config\loginusers.vdf, else the last one the frontend reported.
local function steam_id()
    if frontend_steam_id then return frontend_steam_id end
    local steam = cli.dirname(cli.dirname(cli.dirname(plugin_dir()))) -- <Steam>\millennium\plugins\daisy
    if steam ~= "" then
        local id = cli.loginusers_steam_id(read_text(fs.join(steam, "config", "loginusers.vdf")))
        if id then return id end
    end
    local saved = load_state().steam_id
    return cli.steam_id_ok(saved) and saved or nil
end

local CMD_OK = "DAISY_EXIT_0"

--- daisy-daemon with `args` (fixed or validated words: no quoting needed); whether it exited 0, and its output.
local function daemon_ok(args)
    local exe = daemon_path()
    if not exe then return false, NO_DAEMON end
    for _, a in ipairs(args) do
        if not cli.cmd_arg_ok(a) or a:find("[%s&|<>^]") then return false, "argument not allowed: " .. tostring(a) end
    end
    -- (2>&1: daisy-daemon says what went wrong on stderr)
    local out = capture('"' .. cli.cmd_quote(exe) .. " " .. table.concat(args, " ") .. " 2>&1 && echo " .. CMD_OK .. '"')
    local at = out:find(CMD_OK, 1, true)
    if at then return true, out:sub(1, at - 1) end
    return false, out
end

--- `accounts prefer --list --json`: { [product_id] = profile_id }, or nil when daisy-daemon can't say.
local function prefer_list()
    local data = daemon_json(table.concat(cli.prefer_list_args(steam_id()), " "))
    return data ~= nil and cli.prefer_list(data) or nil
end

--- `accounts prefer <id> <profile_id>` (or `--clear` with nil): true, or false and why not.
local function set_prefer(id, profile_id)
    local okc, args = pcall(cli.prefer_args, id, profile_id, steam_id())
    if not okc then return false, tostring(args) end
    local okd, out = daemon_ok(args)
    if okd then return true end
    return false, "daisy-daemon didn't save it: " .. (out:gsub("%s+", " ")):sub(1, 200)
end

--- How many stored `accounts` own game `g`.
local function owner_count(g, accounts)
    local n = 0
    for _, p in ipairs((g and g.accounts) or {}) do
        if cli.profile_id_ok(p) and find_account(accounts, p) then n = n + 1 end
    end
    return n
end

-- ── Library and play ─────────────────────────────────────────────────────────────────────────────────────────────

--- Everything the frontend needs to build the library: games, accounts, daemon.
function GetLibrary()
    local exe = daemon_path()
    local library, errors, source, accounts = {}, {}, nil, nil
    if exe then
        library, errors, source = fetch_library()
        accounts = list_accounts()
    end
    local games = cli.library_games(library, read_json(backend_path("catalog.json")) or {})
    for _, g in ipairs(games) do
        local ps = product_state(g.product_id)
        local status = job_status(g.product_id, ps)
        if ps.installed and type(ps.install_dir) == "string" and not g.installed then
            -- Installed by this plugin into a folder the registry doesn't know about.
            g.installed, g.install_dir = true, ps.install_dir
            g.exe = ps.exe or ((type(g.start_exe) == "string" and g.start_exe ~= "") and fs.join(ps.install_dir, g.start_exe) or nil)
        elseif ps.uninstalled and g.installed and not (type(g.exe) == "string" and fs.exists(g.exe)) then
            -- Uninstalled here; the registry entry daisy-daemon couldn't remove (unelevated) still names it.
            g.installed, g.install_dir, g.exe = false, nil, nil
        end
        if status and status.state == "running" then g.job = status end
        if not g.installed then g.update_available = false end
        g.running = refresh_running(g.product_id, ps)
        g.last_played, g.playtime_minutes = ps.last_played or 0, ps.playtime_minutes or 0
        g.account = account_for(g, ps, accounts)
        g.account_choice = (ps.account and g.account == ps.account) and ps.account or nil
    end
    -- Games with a Steam counterpart that 2+ stored accounts own: the account `listen` plays them as when Steam starts
    -- them (`steam_account`; the frontend's picker on Steam's page). daisy-daemon's `accounts prefer --list` is the
    -- truth, asked only when there is such a game; state.json's copy stands in when it can't answer.
    local prefs, dirty = nil, false
    for _, g in ipairs(games) do
        if g.steam_app_id and accounts and owner_count(g, accounts) >= 2 then
            if prefs == nil then prefs = prefer_list() or false end
            local ps = product_state(g.product_id)
            if prefs and ps.steam_account ~= prefs[g.product_id] then ps.steam_account, dirty = prefs[g.product_id], true end
            g.steam_account = account_for(g, { account = ps.steam_account }, accounts)
            g.steam_account_choice = (ps.steam_account and g.steam_account == ps.steam_account) and ps.steam_account or nil
        end
    end
    if dirty then save_state() end
    return ok({ daemon = exe or "", games = games, accounts = accounts or {}, errors = errors, source = source or "daemon" })
end

--- The account daisy-daemon's `listen` plays Steam-owned game `product_id` as, for this Steam user
--- (`accounts prefer`); an empty profile_id goes back to automatic. Returns { account, account_choice }.
function SetSteamGameAccount(...)
    local args = call_args({ "product_id", "profile_id" }, ...)
    local id = product_arg(args)
    if not id or id > 0x7FFFFFFF then return err("SetSteamGameAccount: missing product_id") end
    local raw = args.profile_id
    local accounts, e = list_accounts()
    if not accounts then return err(e) end
    local g = cached_game(id)
    local p = nil
    if raw ~= nil and raw ~= "" then
        p = profile_arg(args)
        if not p then return err("That isn't a Ubisoft profile id.") end
        if not find_account(accounts, p) then return err("No stored account has that profile id.") end
        local owns = false
        for _, o in ipairs((g and g.accounts) or {}) do owns = owns or o == p end
        if not owns then return err("That account doesn't own this game.") end
    end
    local okp, pe = set_prefer(id, p)
    if not okp then return err(pe) end
    local ps = product_state(id)
    ps.steam_account = p
    save_state()
    log(("product %d on Steam: plays as %s"):format(id, p or "the automatic choice"))
    return ok({ account = account_for(g, { account = p }, accounts), account_choice = p })
end

--- Start `daisy-daemon run <product_id>` detached; returns its PID.
function Launch(...)
    local id = product_arg(call_args({ "product_id" }, ...))
    if not id then return err("Launch: missing product_id") end
    local exe = daemon_path()
    if not exe then return err(NO_DAEMON) end
    local ps = product_state(id)
    if refresh_running(id, ps) then return ok({ pid = ps.pid, already_running = true }) end
    local run_args = { "run", tostring(id) }
    add_account_arg(run_args, id, ps)
    if ps.installed and type(ps.exe) == "string" and ps.exe ~= "" then
        -- An install of our own: daisy-daemon's registry lookup won't find it, so name the executable, and the folder
        -- it was installed into (the game's root, which the executable's folder may not be).
        run_args[#run_args + 1] = "--exe"; run_args[#run_args + 1] = ps.exe
        if type(ps.install_dir) == "string" and ps.install_dir ~= "" then
            run_args[#run_args + 1] = "--dir"; run_args[#run_args + 1] = ps.install_dir
        end
    end
    for _, a in ipairs(run_args) do
        if not cli.cmd_arg_ok(a) then return err("Launch: argument not allowed: " .. tostring(a)) end
    end
    local p, e = spawn_exe("Launch " .. id, exe, run_args)
    if not p then return err(e) end
    ps.pid, ps.start, ps.started, ps.last_played = p.pid, p.start, p.started, p.started
    save_state()
    return ok({ pid = p.pid, last_played = ps.last_played })
end

--- Which products have a live `run`, with last-played/playtime (polled by the frontend while a game runs).
function GetStatus()
    local out = {}
    for key, ps in pairs(load_state().products) do
        out[#out + 1] = { product_id = tonumber(key), running = refresh_running(key, ps),
            last_played = ps.last_played or 0, playtime_minutes = ps.playtime_minutes or 0 }
    end
    return ok({ products = out })
end

--- Stop a running game: kill the `run` process tree (daisy-daemon and what it started).
function Stop(...)
    local id = product_arg(call_args({ "product_id" }, ...))
    if not id then return err("Stop: missing product_id") end
    local ps = product_state(id)
    if not refresh_running(id, ps) then return ok({ stopped = false }) end
    capture(cli.taskkill_command(ps.pid))
    refresh_running(id, ps)
    return ok({ stopped = true })
end

-- ── Install / update / uninstall jobs ────────────────────────────────────────────────────────────────────────────
--
-- `daisy-daemon install|update|uninstall <id> --json` runs detached, its NDJSON going to data/job-<id>.jsonl and
-- stderr to job-<id>.err. products[id].job = { kind, pid, start, dir, start_exe, started, cancelled, result,
-- finished_at }. An install into a folder the registry doesn't know (no HKLM unelevated) is tracked as
-- products[id].installed / install_dir / exe; `pending_dir` keeps an unfinished install's folder so INSTALL resumes it.

local JOB_HEAD_BYTES, JOB_TAIL_BYTES = 4096, 65536
local KEEP_FINISHED_SECONDS = 600
local JOB_VERB = { install = "installing", update = "updating", uninstall = "uninstalling" }

local function job_files(id)
    return data_path("job-" .. tostring(id) .. ".jsonl"), data_path("job-" .. tostring(id) .. ".err")
end

local function default_install_root()
    local s = load_state()
    if type(s.install_root) == "string" and s.install_root ~= "" then return s.install_root end
    return fs.join(utils.getenv("LOCALAPPDATA") or "", "daisy", "games")
end

--- The start and the newest part of the job's NDJSON (at most JOB_HEAD_BYTES + JOB_TAIL_BYTES are read).
local function read_job_events(path)
    if not fs.exists(path) then return "" end
    local okr, text = pcall(cli.read_job_window, path, JOB_HEAD_BYTES, JOB_TAIL_BYTES)
    if okr and type(text) == "string" then return text end
    return read_text(path) -- no io library: read it all
end

--- The library's `start_exe` (relative to the install folder, never absolute or with `..`), or nil.
local function library_start_exe(id)
    local r = (cached_game(id) or {}).start_exe
    if type(r) ~= "string" or r == "" or r:find("..", 1, true) or r:match("^%a:") or r:match("^[\\/]") then return nil end
    return r
end

--- A finished (or failed, or cancelled) job: book its outcome in the product's state, once.
local function finalize_job(id, ps, status)
    local job, f = ps.job, status.finished
    if status.state == "finished" and job.kind == "install" then
        ps.installed = true
        ps.install_dir = (f and f.install_dir) or job.dir
        ps.exe = (job.start_exe and job.start_exe ~= "") and fs.join(ps.install_dir, job.start_exe) or nil
        ps.uninstalled, ps.pending_dir = nil, nil
        status.install_dir, status.exe = ps.install_dir, ps.exe
    elseif status.state == "finished" and job.kind == "update" then
        -- Now on the latest build: the cached library stops offering UPDATE right away.
        local g, cached = cached_game(tonumber(id))
        if g then
            g.update_available = false
            if g.latest_manifest then g.installed_manifest = g.latest_manifest end
            write_json(library_cache(), cached)
        end
        status.update_available = false
        status.install_dir = (f and f.install_dir) or status.install_dir or job.dir
    elseif status.state == "finished" and job.kind == "uninstall" then
        ps.installed, ps.install_dir, ps.exe, ps.pending_dir = nil, nil, nil, nil
        ps.uninstalled = true
    end
    status.running = false
    job.result, job.pid, job.finished_at = status, nil, os.time()
    save_state()
    log(("product %s: %s %s%s"):format(tostring(id), job.kind, status.state,
        status.error and (": " .. tostring(status.error.message)) or ""))
end

--- The job's status for the frontend, or nil when there is none worth showing.
job_status = function(id, ps)
    local job = ps.job
    if type(job) ~= "table" then return nil end
    if job.result then
        if os.time() - (job.finished_at or 0) > KEEP_FINISHED_SECONDS then return nil end
        return job.result
    end
    local running = alive(job)
    local out, errf = job_files(id)
    local s = cli.job_summary(read_job_events(out), json.decode)
    local p, st = s.progress or {}, s.started or {}
    local status = {
        product_id = tonumber(id), kind = job.kind, started = job.started, pid = job.pid, running = running,
        phase = s.phase, percent = s.percent,
        downloaded = p.downloaded or 0, download_total = p.download_total or st.download_total or 0,
        written = p.written or 0, bytes_total = p.bytes_total or st.bytes_total or 0,
        files_done = p.files_done or 0, files_total = p.files_total or st.files_total or 0, bps = p.bps or 0,
        install_dir = st.install_dir or job.dir, update = st.update or false,
        warnings = s.warnings, warning_count = s.warning_count, failures = s.failures, failed_files = s.failed_files,
    }
    local f = s.finished
    if f then
        status.state = f.ok and "finished" or "failed"
        status.error = (not f.ok) and (type(f.error) == "table" and f.error or { kind = "Unknown", message = tostring(f.error) }) or nil
        status.up_to_date, status.removed_files, status.kept_files = f.up_to_date, f.removed_files, f.kept_files
        if f.install_dir then status.install_dir = f.install_dir end
    elseif running then
        status.state = "running"
    elseif job.cancelled then
        status.state = "cancelled"
    else
        local tail = read_text(errf):gsub("%s+$", ""):sub(-300)
        status.state = "failed"
        status.error = { kind = "Exited", message = "daisy-daemon stopped before finishing" .. (tail ~= "" and (": " .. tail) or ".") }
    end
    if status.state ~= "running" then finalize_job(id, ps, status) end
    return status
end

local function job_running(id, ps)
    local s = job_status(id, ps)
    return s ~= nil and s.state == "running", s
end

--- nil when no job runs for the product, else the answer to a Start<kind> call (already running / busy).
local function busy(id, ps, kind)
    local running, current = job_running(id, ps)
    if not running then return nil end
    if current.kind == kind then return ok({ pid = current.pid, kind = kind, already_running = true, install_dir = current.install_dir }) end
    return err(("Daisy is still %s this game."):format(JOB_VERB[current.kind] or current.kind)
        .. (kind == "uninstall" and " Cancel the download first." or ""))
end

local function start_job(id, ps, kind, args, extra)
    local exe = daemon_path()
    if not exe then return err(NO_DAEMON) end
    local out, errf = job_files(id)
    utils.write_file(out, "") -- nothing stale is read before cmd.exe truncates the file itself
    local p, e = spawn(kind .. " " .. id, cli.job_spawn_command, exe, args, out, errf)
    if not p then return err(e) end
    p.kind = kind
    for k, v in pairs(extra or {}) do p[k] = v end
    ps.job = p
    save_state()
    return ok({ pid = p.pid, kind = kind, started = p.started, install_dir = p.dir })
end

--- What the install dialog starts from: { dir (an unfinished install's folder, else <root>\<name>), root, resumable }.
function GetInstallDefaults(...)
    local args = call_args({ "name", "product_id" }, ...)
    local id = product_arg(args)
    if not id then return err("GetInstallDefaults: missing product_id") end
    local ps, root = product_state(id), default_install_root()
    local resumable = type(ps.pending_dir) == "string" and ps.pending_dir ~= ""
    local dir = resumable and ps.pending_dir or fs.join(root, cli.safe_game_name(args.name, "Ubisoft " .. id))
    return ok({ dir = dir, root = root, resumable = resumable })
end

--- `install <id> --dir <install_dir> [--account <p>] --json` in the background. The executable comes from the cached
--- library (`start_exe`), never from the caller. The folder's parent becomes the default root.
function StartInstall(...)
    local args = call_args({ "install_dir", "product_id" }, ...)
    local id = product_arg(args)
    if not id then return err("StartInstall: missing product_id") end
    local dir, why = cli.install_dir(args.install_dir)
    if not dir then return err(why) end
    local ps = product_state(id)
    local b = busy(id, ps, "install")
    if b then return b end
    if refresh_running(id, ps) then return err("The game is running. Close it before installing.") end
    local s = load_state()
    s.install_root = cli.dirname(dir) ~= "" and cli.dirname(dir) or s.install_root
    ps.pending_dir = dir
    local cmd = { "install", tostring(id), "--dir", dir }
    add_account_arg(cmd, id, ps)
    cmd[#cmd + 1] = "--json"
    return start_job(id, ps, "install", cmd, { dir = dir, start_exe = library_start_exe(id) })
end

--- `update <id> [--dir <dir>] [--account <p>] --json` in the background (only what changed is downloaded). `--dir`
--- for a folder this plugin installed into; otherwise daisy-daemon finds the install itself.
function StartUpdate(...)
    local id = product_arg(call_args({ "product_id" }, ...))
    if not id then return err("StartUpdate: missing product_id") end
    local ps = product_state(id)
    local b = busy(id, ps, "update")
    if b then return b end
    local g = cached_game(id)
    local dir = nil
    if ps.installed and type(ps.install_dir) == "string" then
        local why
        dir, why = cli.install_dir(ps.install_dir)
        if not dir then return err(why) end
    elseif not (g and g.installed) then
        return err("This game isn't installed. Click INSTALL instead.")
    end
    if refresh_running(id, ps) then return err("The game is running. Close it before updating.") end
    local cmd = { "update", tostring(id) }
    if dir then cmd[#cmd + 1] = "--dir"; cmd[#cmd + 1] = dir end
    add_account_arg(cmd, id, ps)
    cmd[#cmd + 1] = "--json"
    return start_job(id, ps, "update", cmd, { dir = dir or (g and type(g.install_dir) == "string" and g.install_dir) or nil })
end

--- `uninstall <id> [--dir <dir>] --json` in the background (`--dir` for a folder this plugin installed into).
function StartUninstall(...)
    local id = product_arg(call_args({ "product_id" }, ...))
    if not id then return err("StartUninstall: missing product_id") end
    local ps = product_state(id)
    local b = busy(id, ps, "uninstall")
    if b then return b end
    if refresh_running(id, ps) then return err("The game is running. Close it, then uninstall again.") end
    local cmd = { "uninstall", tostring(id) }
    if ps.installed and type(ps.install_dir) == "string" and cli.install_dir(ps.install_dir) then
        cmd[#cmd + 1] = "--dir"; cmd[#cmd + 1] = ps.install_dir
    end
    cmd[#cmd + 1] = "--json"
    return start_job(id, ps, "uninstall", cmd, { dir = ps.install_dir })
end

--- Stop a running job (kills its process tree). An install's `.part` files stay, so the next one resumes.
function CancelJob(...)
    local id = product_arg(call_args({ "product_id" }, ...))
    if not id then return err("CancelJob: missing product_id") end
    local ps = product_state(id)
    local running, current = job_running(id, ps)
    if not running then return ok({ cancelled = false, job = current }) end
    -- Check again right before killing: only ever the process we started.
    if not alive(ps.job) then return ok({ cancelled = false, job = job_status(id, ps) }) end
    capture(cli.taskkill_command(ps.job.pid))
    ps.job.cancelled = true
    save_state()
    local after = job_status(id, ps)
    return ok({ cancelled = after == nil or after.state ~= "running", resumable = current.kind == "install" or current.kind == "update", job = after })
end

--- `{ job }` for `product_id`, or `{ jobs }`: every running or recently finished job. A status: { product_id, kind,
--- state = running|finished|failed|cancelled, phase, percent, downloaded, download_total, written, bytes_total,
--- files_done, files_total, bps, install_dir, exe, warnings, failures, error }.
function GetJobStatus(...)
    local id = product_arg(call_args({ "product_id" }, ...))
    if id then return ok({ job = job_status(id, product_state(id)) }) end
    local jobs = {}
    for key, ps in pairs(load_state().products) do
        local s = job_status(key, ps)
        if s then jobs[#jobs + 1] = s end
    end
    return ok({ jobs = jobs })
end

-- ── Account avatars ──────────────────────────────────────────────────────────────────────────────────────────────
--
-- Pictures from Ubisoft's avatar CDN, kept as data: URLs in data/avatars/<profile id>.txt with fetch times in
-- avatars/index.json: served without a download for AVATAR_TTL; "no picture" remembered for AVATAR_MISSING_TTL;
-- while offline the old copy is served and the CDN isn't asked again for AVATAR_OFFLINE_RETRY.

local AVATAR_TTL = 7 * 24 * 3600
local AVATAR_MISSING_TTL = 24 * 3600
local AVATAR_OFFLINE_RETRY = 10 * 60
local avatar_index_cache = nil
local avatar_offline_until = {} -- profile id → os.time() before which the CDN isn't tried again (this session)

local function avatar_index_path() return backend_path("data", "avatars", "index.json") end
local function avatar_file(p) return backend_path("data", "avatars", p .. ".txt") end

local function avatar_index()
    if not avatar_index_cache then
        local idx = read_json(avatar_index_path())
        avatar_index_cache = type(idx) == "table" and idx or {}
    end
    return avatar_index_cache
end

local function saved_avatar(p)
    local s = read_text(avatar_file(p))
    return cli.avatar_data_url_ok(s) and s or nil
end

local function stale_avatar(p)
    local url = saved_avatar(p)
    return ok(url and { url = url, stale = true } or { missing = true, offline = true })
end

--- `{ profile_id }` → { url } (a data: URL), or { missing = true } (show the initial). `offline` / `stale`: a newer
--- picture couldn't be fetched.
function GetAvatar(...)
    local p = profile_arg(call_args({ "profile_id" }, ...))
    if not p then return err("That isn't a Ubisoft profile id.") end
    local now, idx = os.time(), avatar_index()
    local e = type(idx[p]) == "table" and idx[p] or nil
    local checked = e and tonumber(e.checked) or nil
    if checked and checked <= now then
        if e.missing and now - checked < AVATAR_MISSING_TTL then return ok({ missing = true }) end
        if not e.missing and now - checked < AVATAR_TTL then
            local url = saved_avatar(p)
            if url then return ok({ url = url }) end
        end
    end
    if (avatar_offline_until[p] or 0) > now then return stale_avatar(p) end
    local result = cli.avatar_result(capture(cli.avatar_fetch_command(p, avatar_file(p))))
    local url = result == "ok" and saved_avatar(p) or nil
    if url or result ~= "offline" then
        idx[p] = url and { checked = now } or { checked = now, missing = true }
        write_json(avatar_index_path(), idx)
        return ok(url and { url = url } or { missing = true })
    end
    warn(("GetAvatar: Ubisoft's avatar CDN didn't answer for %s"):format(p))
    avatar_offline_until[p] = now + AVATAR_OFFLINE_RETRY
    return stale_avatar(p)
end

-- ── The dormant listener ─────────────────────────────────────────────────────────────────────────────────────────
--
-- `daisy-daemon listen --watch-pid <steam.exe>` answers Ubisoft games started from Steam itself. It runs only while
-- Replace Ubisoft Connect is on AND at least one account is signed in; otherwise the real Ubisoft Connect is left
-- alone. Nothing here polls: plugin load / unload, the switch and sign-in / remove start or stop it, each time after
-- asking daisy-daemon (`listen --status`) whether one runs, so a listener that exited on its own is started again and
-- one already running isn't started twice. It is single-instance, idle until a Ubisoft game opens, and exits by
-- itself with Steam.

local runtime_status -- (defined with Replace Ubisoft Connect below)
local LISTEN_STOP_TIMEOUT_MS = 2000
local listener_on = false -- this VM started it (or found it running while wanted) and hasn't stopped it since
local listener_steam_id = nil -- the --steam-id this VM started it with (nil: none, or not started here)

--- steam.exe's PID, or nil. Millennium runs each Lua backend in its own millennium.luavm64.exe, which steam.exe starts:
--- Steam is an ancestor of this process, not this process. (Looked up once.)
local steam_pid_looked, steam_pid_cache = false, nil
local function steam_pid()
    if not steam_pid_looked then
        steam_pid_looked = true
        if win32 and win32.can_walk then
            steam_pid_cache = win32.steam_pid()
        else
            steam_pid_cache = tonumber((capture(cli.ancestor_command("steam.exe")):match("(%d+)")))
        end
    end
    return steam_pid_cache
end

--- Whether a listener runs now, by `listen --status`; and that state. An unrecognised answer counts as not running.
local function listener_running()
    local out = daemon("listen --status") -- (fixed arguments)
    local st = cli.listen_state(out)
    return st ~= nil and st ~= "not running", st
end

--- Whether the listener should run. Pass `active` / `accounts` (a count) when already known; the rest is read from
--- daisy-daemon, Replace Ubisoft Connect first (when it is off nothing else is asked). An error reading either is a no.
local function listener_wanted(active, accounts)
    if active == nil then
        local st = runtime_status()
        active = st ~= nil and st.active
    end
    if not active then return false end
    if accounts == nil then
        local list = list_accounts(true)
        accounts = list and #list or 0
    end
    return cli.listener_wanted(active, accounts)
end

--- `daisy-daemon listen --watch-pid <steam>`, detached and hidden (CreateProcessW: ~5 ms, no console flash), unless
--- `listen --status` says one runs already.
local function start_listener(why)
    local exe = daemon_path()
    if not exe then return false end
    local running, st = listener_running()
    if running then
        log(("listener: already running (%s); %s"):format(st, why))
        listener_on = true
        return true
    end
    local sp = steam_pid()
    if not sp then
        warn("listener: Steam's process wasn't found; not starting it (" .. why .. ")")
        return false
    end
    local sid = steam_id() -- (none: `listen` goes without --steam-id)
    listener_on = spawn_exe(("listener, watching Steam pid %d (%s)"):format(sp, why), exe, cli.listen_args(sp, sid)) ~= nil
    if listener_on then listener_steam_id = sid end
    return listener_on
end

--- `daisy-daemon listen --stop`, waiting at most LISTEN_STOP_TIMEOUT_MS so Steam's shutdown is never held up: through
--- CreateProcessW, else (no FFI, not an .exe) PowerShell's Start-Process + WaitForExit, which adds its own start-up.
local function stop_listener(why)
    listener_on = false
    local exe = daemon_path()
    if not exe then return false end
    log("listener: stopping (" .. why .. ")")
    if win32 then
        local code, e, pid = win32.run(exe, cli.listen_stop_args(), LISTEN_STOP_TIMEOUT_MS)
        if code == 0 then return true end
        if code or pid then -- (it ran: no second try)
            warn("listener: listen --stop: " .. (code and ("exit code " .. code) or tostring(e)))
            return false
        end
    end
    local okc, cmd = pcall(cli.run_wait_command, exe, cli.listen_stop_args(), LISTEN_STOP_TIMEOUT_MS)
    if not okc then return false end
    local out = capture(cmd)
    local code = cli.run_wait_exit_code(out)
    if code ~= 0 then warn("listener: listen --stop: " .. (code and ("exit code " .. code) or out:sub(1, 200))) end
    return code == 0
end

--- Make the listener match: started if wanted (unless one runs), else stopped if one runs.
local function sync_listener(why, active, accounts)
    if listener_wanted(active, accounts) then return start_listener(why) end
    if listener_on or listener_running() then stop_listener(why) end
    return false
end

--- The frontend's Steam user (App.m_CurrentUser.strSteamID, a SteamID64 string), so `listen` / `accounts prefer` get
--- the right `--steam-id` even before loginusers.vdf is written. A dormant listener not started with it (another
--- user, none, or not started here) starts again with it; one serving a game is left alone.
function SetSteamUser(...)
    local id = call_args({ "steam_id" }, ...).steam_id
    if not cli.steam_id_ok(id) then return err("SetSteamUser: steam_id must be a SteamID64 (digits)") end
    frontend_steam_id = id
    local s = load_state()
    if s.steam_id ~= id then s.steam_id = id; save_state() end
    local restarted = false
    if listener_on and listener_steam_id ~= id then
        local running, st = listener_running()
        if not running or st == "dormant" then
            if running then stop_listener("Steam user " .. id) end
            restarted = start_listener("Steam user " .. id)
        end
    end
    return ok({ steam_id = id, listener_restarted = restarted })
end

-- ── Account management ───────────────────────────────────────────────────────────────────────────────────────────

local LOGIN_GIVE_UP_SECONDS = 30 * 60

local function login_process(login) return type(login) == "table" and login.process or "daisy-daemon" end
local function login_alive(login) return alive(login, login_process(login)) end

--- { accounts = [{ profile_id, display_name, default }], adding (a sign-in window is open) }.
function GetAccounts()
    if not daemon_path() then return err(NO_DAEMON) end
    local accounts, e = list_accounts()
    if not accounts then return err(e) end
    return ok({ accounts = accounts, adding = login_alive(load_state().login) })
end

--- Open Ubisoft's sign-in page (`daisy-daemon login`, a visible window) without waiting; GetLoginStatus follows it.
function AddAccount()
    local exe = daemon_path()
    if not exe then return err(NO_DAEMON) end
    local s = load_state()
    if login_alive(s.login) then return ok({ already_running = true, pid = s.login.pid }) end
    local before = {}
    for _, a in ipairs(list_accounts() or {}) do before[#before + 1] = a.profile_id end
    local p, e = spawn_exe("AddAccount", exe, { "login" }, true)
    if not p then return err(e) end
    p.process, p.before = cli.process_name(exe), before
    s.login = p
    save_state()
    accounts_cache = nil -- the sign-in window may add an account at any moment
    return ok({ pid = p.pid, started = p.started })
end

--- { state = none|running|finished, added = [new accounts], accounts }: "finished" once the window has closed.
function GetLoginStatus()
    local s = load_state()
    local login = s.login
    if type(login) ~= "table" then return ok({ state = "none" }) end
    if alive_within(login, login_process(login), LOGIN_GIVE_UP_SECONDS) then return ok({ state = "running", started = login.started }) end
    s.login = nil
    save_state()
    local accounts = list_accounts() or {}
    local had, added = {}, {}
    for _, p in ipairs(login.before or {}) do had[p] = true end
    for _, a in ipairs(accounts) do
        if not had[a.profile_id] then added[#added + 1] = a end
    end
    log(("AddAccount: sign-in window closed, %d account(s) added"):format(#added))
    if #added > 0 then sync_listener("account signed in", nil, #accounts) end
    return ok({ state = "finished", added = added, accounts = accounts })
end

--- `accounts default|remove <profile_id>` for a stored account; returns the accounts afterwards.
local function account_command(verb, args)
    local p = profile_arg(args)
    if not p then return nil, "That isn't a Ubisoft profile id." end
    local before, e = list_accounts()
    if not before then return nil, e end
    if not find_account(before, p) then return nil, "No stored account has that profile id." end
    accounts_cache = nil
    local out, de = daemon(("accounts %s %s"):format(verb, p)) -- p: letters, digits and `-` only
    if not out then return nil, de end
    local after, ae = list_accounts()
    if not after then return nil, ae end
    return after, nil, out
end

--- Make a stored account the default (the one daisy-daemon uses when a game doesn't name one).
function SetDefaultAccount(...)
    local args = call_args({ "profile_id" }, ...)
    local accounts, e, out = account_command("default", args)
    if not accounts then return err(e) end
    local a = find_account(accounts, profile_arg(args))
    if not (a and a.default) then return err("daisy-daemon didn't change the default account: " .. tostring(out):sub(1, 200)) end
    return ok({ accounts = accounts })
end

--- Forget a stored account; games set to play under it go back to the automatic choice.
function RemoveAccount(...)
    local args = call_args({ "profile_id" }, ...)
    local accounts, e, out = account_command("remove", args)
    if not accounts then return err(e) end
    local p = profile_arg(args)
    if find_account(accounts, p) then return err("daisy-daemon didn't remove the account: " .. tostring(out):sub(1, 200)) end
    -- Games set to it go back to automatic, here and (Steam-owned games) in daisy-daemon's `accounts prefer`.
    for _, ps in pairs(load_state().products) do
        if ps.account == p then ps.account = nil end
        if ps.steam_account == p then ps.steam_account = nil end
    end
    save_state()
    for id, q in pairs(prefer_list() or {}) do
        if q == p then
            local okp, pe = set_prefer(id, nil)
            if not okp then warn(("RemoveAccount: product %d's Steam account: %s"):format(id, pe)) end
        end
    end
    if #accounts == 0 then stop_listener("last account removed") end
    return ok({ accounts = accounts })
end

--- Choose which owning account plays `product_id`; an empty profile_id goes back to automatic. Returns { account }.
function SetGameAccount(...)
    local args = call_args({ "product_id", "profile_id" }, ...)
    local id = product_arg(args)
    if not id then return err("SetGameAccount: missing product_id") end
    local ps = product_state(id)
    local raw = args.profile_id
    local accounts, e = list_accounts()
    if not accounts then return err(e) end
    local g = cached_game(id)
    if raw == nil or raw == "" then
        ps.account = nil
    else
        local p = profile_arg(args)
        if not p then return err("That isn't a Ubisoft profile id.") end
        if not find_account(accounts, p) then return err("No stored account has that profile id.") end
        local owns = false
        for _, o in ipairs((g and g.accounts) or {}) do owns = owns or o == p end
        if not owns then return err("That account doesn't own this game.") end
        ps.account = p
    end
    save_state()
    return ok({ account = account_for(g, ps, accounts), account_choice = ps.account })
end

-- ── Replace Ubisoft Connect ──────────────────────────────────────────────────────────────────────────────────────
--
-- The settings switch. Its state is `setup --status --json` (read-only): `active` when the launcher's InstallDir
-- points at Daisy's runtime. Flipping it runs `setup --json` / `setup --restore --json` as administrator through
-- runtime_setup.ps1, detached so the Lua VM never waits on the UAC prompt; the script reports in
-- data/runtime-job.json. A cancelled prompt or a failed setup leaves InstallDir as it was.

local RUNTIME_GIVE_UP_SECONDS = 20 * 60 -- setup downloads the runtime from Ubisoft's CDN
local RUNTIME_JOB_STATES = { waiting = true, running = true, finished = true, cancelled = true, error = true }

local function runtime_job_file() return backend_path("data", "runtime-job.json") end

--- The switch's state: { active, ready, problem? }, or nil and why not.
runtime_status = function()
    local data, e = daemon_json("setup --status --json")
    if not data then return nil, e end
    if data.ok ~= true or type(data.status) ~= "table" then
        local m = type(data.error) == "table" and data.error.message or nil
        return nil, "daisy-daemon couldn't read the launcher setup: " .. tostring(m or "no status"):sub(1, 200)
    end
    local r = { active = data.status.active == true, ready = data.status.runtime_ready == true }
    if r.active and not r.ready then
        r.problem = "Some of Daisy's runtime files are missing or changed. Turn this off and on again to repair them."
    end
    return r
end

--- data/runtime-job.json, keeping only well-formed fields.
local function read_runtime_job()
    local j = read_json(runtime_job_file())
    if type(j) ~= "table" or not RUNTIME_JOB_STATES[j.state] then return nil end
    local out = { state = j.state }
    local code = tonumber(j.exit_code)
    if code and code == math.floor(code) then out.exit_code = code end
    if type(j.error) == "string" then out.error = j.error:gsub("%c", " "):sub(1, 200) end
    return out
end

local function runtime_phase(j) return (j and j.state == "running") and "working" or "approval" end

--- { active, ready, problem?, job = { state = running, action, phase } | nil }.
function GetRuntimeStatus()
    if not daemon_path() then return err(NO_DAEMON) end
    local r, e = runtime_status()
    if not r then return err(e) end
    local j = load_state().runtime_job
    if alive(j) then r.job = { state = "running", action = j.action, phase = runtime_phase(read_runtime_job()) } end
    return ok(r)
end

--- { enabled = true|false }: starts the administrator step and returns at once ({ started, action }). One at a time.
function SetRuntimeEnabled(...)
    local enabled = bool_arg(call_args({ "enabled" }, ...).enabled)
    if enabled == nil then return err("SetRuntimeEnabled: `enabled` must be true or false") end
    local action = enabled and "enable" or "restore"
    local s = load_state()
    if alive(s.runtime_job) then return ok({ already_running = true, action = s.runtime_job.action }) end
    local exe = daemon_path()
    if not exe then return err(NO_DAEMON) end
    local script, se = backend_script("runtime_setup.ps1")
    if not script then return err(se) end
    local job = runtime_job_file()
    if fs.exists(job) then pcall(utils.write_file, job, "{}") end -- no earlier outcome may pass for this one's
    -- Turning it off stops the listener at once (turning it on starts it once setup has succeeded). If it was wanted,
    -- the script gets Steam's PID and starts it again itself when the restore doesn't happen (UAC declined, a
    -- failure), even if the panel is closed and nobody asks GetRuntimeJobStatus.
    local listen_pid = nil
    if not enabled then
        listen_pid = listener_wanted() and steam_pid() or nil
        stop_listener("Replace Ubisoft Connect turned off")
    end
    local p, e = spawn("SetRuntimeEnabled " .. action, cli.runtime_setup_spawn_command, script, exe, action, job,
        data_path("runtime-setup.log"), data_path("runtime-setup.err"), listen_pid, listen_pid and steam_id() or nil)
    if not p then
        if not enabled then sync_listener("Replace Ubisoft Connect is still on") end
        return err(e)
    end
    p.action = action
    s.runtime_job = p
    save_state()
    return ok({ started = true, action = action })
end

--- { state = none } | { state = running, phase = approval|working } | { state = finished, action, succeeded,
--- cancelled?, error?, status? } (status: GetRuntimeStatus's fields, read afresh).
function GetRuntimeJobStatus()
    local s = load_state()
    local j = s.runtime_job
    if type(j) ~= "table" then return ok({ state = "none" }) end
    local result = read_runtime_job()
    local running, timed_out = alive_within(j, JOB_PROCESS, RUNTIME_GIVE_UP_SECONDS)
    if running then return ok({ state = "running", action = j.action, phase = runtime_phase(result) }) end
    if timed_out then
        warn("GetRuntimeJobStatus: the administrator step has run for 20 minutes; no longer waiting for it")
        result = { state = "error", error = "It took too long. Try again." }
    end
    s.runtime_job = nil
    save_state()
    local r = { state = "finished", action = j.action, succeeded = false }
    if not result or result.state == "waiting" or result.state == "running" then
        r.error = "The administrator step ended without saying how it went."
    elseif result.state == "cancelled" then
        r.cancelled = true
    elseif result.state == "error" then
        r.error = result.error or "The administrator step failed."
    elseif result.exit_code ~= 0 then
        r.error = ("Setup didn't finish (exit code %s). Details are in %%LOCALAPPDATA%%\\daisy\\daisy-daemon.log.")
            :format(tostring(result.exit_code))
    else
        r.succeeded = true
    end
    local st, e = runtime_status()
    if st then r.status = st elseif r.succeeded then r.error = e end
    -- On after a successful setup (or still on after a declined restore): start the listener if anyone is signed in.
    if st then sync_listener("Replace Ubisoft Connect " .. (st.active and "on" or "off"), st.active) end
    log(("SetRuntimeEnabled: %s %s"):format(tostring(j.action), r.succeeded and "done"
        or (r.cancelled and "cancelled at the UAC prompt" or ("failed: " .. tostring(r.error)))))
    return ok(r)
end

-- ── Self-update ──────────────────────────────────────────────────────────────────────────────────────────────────
--
-- Releases come from the GitHub repo hardcoded in updater.ps1 (no setting can point elsewhere). CheckForUpdates runs
-- it detached, at most once every UPDATE_INTERVAL; it checks, downloads, verifies (SHA256) and swaps in a newer
-- release by itself and reports in data/update-status.json. `updated` is true once per version: offer RestartSteam.

local UPDATE_REPO = "spiiritual/daisy"
local UPDATE_INTERVAL = 6 * 3600
local UPDATER_GIVE_UP_SECONDS = 15 * 60
local UPDATE_STATES = { checking = true, current = true, updated = true, error = true }
local loaded_version = nil -- the version this Lua code is (plugin.json when it was loaded)

--- plugin.json's version (X.Y.Z), or nil.
local function installed_version()
    local p = read_json(fs.join(plugin_dir(), "plugin.json"))
    local v = type(p) == "table" and p.version or nil
    return cli.version_ok(v) and v or nil
end

--- data/update-status.json, keeping only well-formed fields.
local function read_update_status()
    local s = read_json(backend_path("data", "update-status.json"))
    if type(s) ~= "table" or not UPDATE_STATES[s.state] then return nil end
    local out = { state = s.state, checked_at = tonumber(s.checked_at) }
    for _, k in ipairs({ "current", "latest", "version", "from" }) do
        if cli.version_ok(s[k]) then out[k] = s[k] end
    end
    if type(s.error) == "string" then out.error = s.error:sub(1, 300) end
    return out
end

--- A background update check unless one ran in the last UPDATE_INTERVAL or is running: { started, pid } |
--- { throttled, next_check } | { running }.
function CheckForUpdates()
    local s, now = load_state(), os.time()
    if alive(s.updater) then return ok({ running = true }) end
    local last = tonumber(s.update_checked_at)
    if last and last <= now and now - last < UPDATE_INTERVAL then
        return ok({ throttled = true, next_check = last + UPDATE_INTERVAL })
    end
    local version = installed_version()
    if not version then return err("plugin.json has no X.Y.Z version") end
    local script, se = backend_script("updater.ps1")
    if not script then return err(se) end
    local p, e = spawn(("CheckForUpdates (%s, newer than v%s)"):format(UPDATE_REPO, version), cli.ps_file_command,
        script, { "-PluginDir", plugin_dir() }, data_path("update.log"), data_path("update.err"))
    if not p then return err(e) end
    s.update_checked_at, s.updater = now, p
    save_state()
    return ok({ started = true, pid = p.pid })
end

--- { running, state = checking|current|updated|error, current, latest / version, error, updated } (`updated`: true
--- once per version, when a newer version was installed and Steam hasn't been restarted since).
function GetUpdateStatus()
    local s = load_state()
    local running = false
    if s.updater then
        local timed_out
        running, timed_out = alive_within(s.updater, JOB_PROCESS, UPDATER_GIVE_UP_SECONDS)
        if timed_out then warn("GetUpdateStatus: the updater has run for 15 minutes; stopped it") end
        if not running then
            s.updater = nil
            save_state()
        end
    end
    local st = read_update_status()
    local r = { running = running, current = installed_version(), loaded = loaded_version }
    if st and not (st.state == "checking" and not running) then
        r.state, r.latest, r.version, r.error, r.checked_at = st.state, st.latest, st.version, st.error, st.checked_at
    end
    if not running and st and st.state == "updated" and st.version and s.update_prompted ~= st.version then
        s.update_prompted = st.version
        save_state()
        r.updated = st.version ~= loaded_version -- (already running it: Steam was restarted before the prompt)
    end
    return ok(r)
end

--- Restart Steam (to load an installed update): restart_steam.cmd, detached, asks Steam to exit and starts it again.
function RestartSteam()
    local script, se = backend_script("restart_steam.cmd")
    if not script then return err(se) end
    local p, e = spawn("RestartSteam", cli.job_spawn_command, script, {}, data_path("restart-steam.log"), data_path("restart-steam.err"))
    if not p then return err(e) end
    return ok({ started = true })
end

--- Frontend log lines end up in Millennium's log for this plugin.
function Log(...)
    log("[frontend] " .. tostring(call_args({ "message" }, ...).message or ""))
    return ok()
end

-- ── Lifecycle ────────────────────────────────────────────────────────────────────────────────────────────────────

return {
    on_load = function()
        loaded_version = installed_version()
        log(("loading v%s, Millennium %s"):format(tostring(loaded_version), tostring(millennium.version and millennium.version() or "?")))
        local exe = daemon_path()
        if exe then log("daisy-daemon: " .. exe) else warn("daisy-daemon not found; set daemon_path in backend/daisy.json") end
        millennium.ready()
        -- After ready(): this runs in our own luavm process, so Steam never waits on it (two short daemon calls,
        -- ~0.15 s, only the first when Replace Ubisoft Connect is off).
        if exe then
            local okl, e = pcall(function()
                if listener_wanted() then start_listener("Steam started") end
            end)
            if not okl then warn("listener: " .. tostring(e)) end
        end
    end,
    on_frontend_loaded = function() log("frontend loaded") end,
    on_unload = function()
        log("unloading")
        -- (Only if this VM ran it: with Replace Ubisoft Connect off, unloading costs nothing. It also exits with Steam.)
        if listener_on then
            local oku, e = pcall(stop_listener, "plugin unloading")
            if not oku then warn("listener: " .. tostring(e)) end
        end
    end,
}
