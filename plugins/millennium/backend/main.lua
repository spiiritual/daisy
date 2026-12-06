-- Daisy Millennium plugin: Lua backend.
--
-- Talks to daisy-daemon through its command line (`library --json`, `accounts --json`, `run`) and keeps a little
-- state of its own (last played, playtime, the PID of a running `run`) in backend/data/state.json, plus the last
-- library in backend/data/library.json.
--
-- Every exported function returns a JSON string: Millennium's IPC only carries booleans, strings and numbers.
-- Frontend calls arrive as one table of named arguments (`Millennium.callServerMethod("daisy", "Launch", {product_id=3352})`).

local millennium = require("millennium")
local utils      = require("utils")
local fs         = require("fs")
local json       = require("json")
local m_logger   = require("logger")
local cli        = require("daisy_cli")

local LITE_MARKER = "UPC-LITE-MARKER-v1"

local function log(msg)  m_logger:info("[daisy] " .. tostring(msg)) end
local function warn(msg) m_logger:warn("[daisy] " .. tostring(msg)) end

local function encode(v)
    local ok, s = pcall(json.encode, v)
    if ok then return s end
    warn("json encode failed: " .. tostring(s))
    return '{"ok":false,"error":"serialization error"}'
end

local function ok(t) t = t or {}; t.ok = true; return encode(t) end
local function err(msg) return encode({ ok = false, error = tostring(msg) }) end

-- ── Paths ────────────────────────────────────────────────────────────────────────────────────────────────────────

local backend_dir = nil
local function backend_path(...)
    if not backend_dir then
        local p = utils.get_backend_path and utils.get_backend_path() or ""
        if p == nil or p == "" then p = fs.current_path() end
        backend_dir = fs.absolute(p)
    end
    return fs.join(backend_dir, ...)
end

local function read_json(path)
    if not fs.exists(path) then return nil end
    local text = utils.read_file(path)
    if not text or text == "" then return nil end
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

-- ── Running commands ─────────────────────────────────────────────────────────────────────────────────────────────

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

local function file_has_marker(path)
    local okr, content = pcall(utils.read_file, path)
    return okr and type(content) == "string" and content:find(LITE_MARKER, 1, true) ~= nil
end

local daemon_cache = nil

--- The daisy-daemon executable: backend/daisy.json `daemon_path` (written by install.ps1), %DAISY_DAEMON%,
--- %LOCALAPPDATA%\daisy\daisy-daemon.exe, or the Ubisoft launcher's upc.exe when it is a Daisy build.
local function daemon_path()
    if daemon_cache and fs.exists(daemon_cache) then return daemon_cache end
    local candidates = {}
    local cfg = read_json(backend_path("daisy.json"))
    if cfg and type(cfg.daemon_path) == "string" and cfg.daemon_path ~= "" then candidates[#candidates + 1] = cfg.daemon_path end
    local env = utils.getenv("DAISY_DAEMON")
    if env and env ~= "" then candidates[#candidates + 1] = env end
    local lad = utils.getenv("LOCALAPPDATA")
    if lad and lad ~= "" then candidates[#candidates + 1] = fs.join(lad, "daisy", "daisy-daemon.exe") end
    for _, p in ipairs(candidates) do
        if fs.exists(p) then daemon_cache = p; return p end
    end
    local pf86 = utils.getenv("ProgramFiles(x86)") or "C:\\Program Files (x86)"
    local upc = fs.join(pf86, "Ubisoft", "Ubisoft Game Launcher", "upc.exe")
    if fs.exists(upc) and file_has_marker(upc) then daemon_cache = upc; return upc end
    return nil
end

local function daemon(args_string)
    local exe = daemon_path()
    if not exe then return nil, "daisy-daemon not found (set daemon_path in backend/daisy.json)" end
    -- `cmd /c ""exe" args"`: the outer quotes keep cmd from mangling a quoted path with spaces.
    return capture('"' .. cli.cmd_quote(exe) .. " " .. args_string .. '"'), nil
end

-- ── State (last played, playtime, running PIDs) ─────────────────────────────────────────────────────────────────

local state_file = function() return backend_path("data", "state.json") end
local state = nil

local function load_state()
    if state then return state end
    state = read_json(state_file()) or {}
    state.products = state.products or {}
    return state
end

local function save_state() write_json(state_file(), state) end

local function product_state(id)
    local s = load_state()
    local key = tostring(id)
    s.products[key] = s.products[key] or {}
    return s.products[key]
end

--- Is `ps.pid` (from a `run`) still alive? Clears it, and books the session's playtime, once it has exited.
local function refresh_running(id, ps)
    if not ps.pid then return false end
    local image = cli.basename(daemon_path() or "daisy-daemon.exe")
    if cli.tasklist_has(capture(cli.tasklist_command(ps.pid)), ps.pid, image) then return true end
    if ps.started then
        local minutes = math.floor((os.time() - ps.started) / 60 + 0.5)
        ps.playtime_minutes = (ps.playtime_minutes or 0) + math.max(minutes, 0)
    end
    log(("product %s: run (pid %s) has exited"):format(tostring(id), tostring(ps.pid)))
    ps.pid, ps.started = nil, nil
    save_state()
    return false
end

-- ── Exported API ─────────────────────────────────────────────────────────────────────────────────────────────────

local function product_arg(args)
    local id = args
    if type(args) == "table" then id = args.product_id or args.productId or args[1] end
    id = tonumber(id)
    if not id or id <= 0 or id ~= math.floor(id) then return nil end
    return id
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

local library_cache = function() return backend_path("data", "library.json") end

--- The Ubisoft library: `daisy-daemon library --json` (what the stored accounts own + what is installed). It signs
--- every account in and asks demux, so it takes a second or two per account; the last good answer is cached in
--- backend/data/library.json and used when the daemon can't answer (offline, say). Without `library` (an older
--- daisy-daemon), installed games from `games --json`.
local function fetch_library()
    local lib, e = daemon_json("library --json")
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

--- Everything the frontend needs to build the library: games, accounts, daemon.
function GetLibrary()
    local exe = daemon_path()
    local library, errors, source = {}, {}, nil
    local accounts = {}
    if exe then
        library, errors, source = fetch_library()
        local a = daemon_json("accounts --json")
        if type(a) == "table" then
            for _, acct in ipairs(a) do
                accounts[#accounts + 1] = { display_name = acct.display_name, profile_id = acct.profile_id, default = acct.default and true or false }
            end
        end
    end
    local catalog = read_json(backend_path("catalog.json")) or {}
    local games = cli.library_games(library, catalog)
    for _, g in ipairs(games) do
        local ps = product_state(g.product_id)
        g.running = refresh_running(g.product_id, ps)
        g.last_played = ps.last_played or 0
        g.playtime_minutes = ps.playtime_minutes or 0
    end
    return ok({ daemon = exe or "", games = games, accounts = accounts, errors = errors, source = source or "daemon" })
end

--- Start `daisy-daemon run <product_id>` detached; returns its PID.
function Launch(args)
    local id = product_arg(args)
    if not id then return err("Launch: missing product_id") end
    local exe = daemon_path()
    if not exe then return err("daisy-daemon not found (set daemon_path in backend/daisy.json)") end
    local ps = product_state(id)
    if refresh_running(id, ps) then return ok({ pid = ps.pid, already_running = true }) end
    local out = capture(cli.detached_spawn_command(exe, { "run", tostring(id) }, cli.dirname(exe)))
    local pid = cli.parse_pid(out)
    if not pid then
        warn("Launch " .. id .. ": no PID from Start-Process: " .. out)
        return err("could not start daisy-daemon: " .. out)
    end
    ps.pid, ps.started, ps.last_played = pid, os.time(), os.time()
    save_state()
    log(("Launch %d: daisy-daemon run started, pid %d"):format(id, pid))
    return ok({ pid = pid, last_played = ps.last_played })
end

--- Which products have a live `run`, with last-played/playtime (polled by the frontend while a game runs).
function GetStatus()
    local s = load_state()
    local out = {}
    for key, ps in pairs(s.products) do
        out[#out + 1] = {
            product_id = tonumber(key),
            running = refresh_running(key, ps),
            last_played = ps.last_played or 0,
            playtime_minutes = ps.playtime_minutes or 0,
        }
    end
    return ok({ products = out })
end

--- Stop a running game: kill the `run` process tree (daisy-daemon and what it started).
function Stop(args)
    local id = product_arg(args)
    if not id then return err("Stop: missing product_id") end
    local ps = product_state(id)
    if not refresh_running(id, ps) then return ok({ stopped = false }) end
    capture(cli.taskkill_command(ps.pid))
    refresh_running(id, ps)
    return ok({ stopped = true })
end

--- Install is not implemented by daisy-daemon yet: the frontend shows a native-styled notice.
function Install(args)
    local id = product_arg(args)
    log("Install requested for product " .. tostring(id) .. " (not implemented yet)")
    return encode({ ok = false, not_implemented = true, error = "Installing Ubisoft games through Daisy is not implemented yet." })
end

function Uninstall(args)
    local id = product_arg(args)
    log("Uninstall requested for product " .. tostring(id) .. " (not implemented yet)")
    return encode({ ok = false, not_implemented = true, error = "Uninstalling Ubisoft games through Daisy is not implemented yet." })
end

--- Frontend log lines end up in Millennium's log for this plugin.
function Log(args)
    local msg = type(args) == "table" and (args.message or "") or tostring(args or "")
    log("[frontend] " .. tostring(msg))
    return ok()
end

-- ── Lifecycle ───────────────────────────────────────────────────────────────────────────────────────────────────

local function on_load()
    log("loading, Millennium " .. tostring(millennium.version and millennium.version() or "?"))
    local exe = daemon_path()
    if exe then log("daisy-daemon: " .. exe) else warn("daisy-daemon not found; set daemon_path in backend/daisy.json") end
    millennium.ready()
end

local function on_frontend_loaded() log("frontend loaded") end
local function on_unload() log("unloading") end

return {
    on_load = on_load,
    on_frontend_loaded = on_frontend_loaded,
    on_unload = on_unload,
}
