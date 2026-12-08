-- Daisy Millennium plugin: Lua backend.
--
-- Talks to daisy-daemon through its command line (`library --json`, `accounts --json|default|remove`, `run`,
-- `install` / `update` / `uninstall --json` as background jobs, `login` as a detached sign-in window) and keeps a
-- little state of its own (last played, playtime, the PID of a running `run`, job or sign-in, installs into folders of
-- the user's choosing, the remembered install folder, the account chosen per game) in backend/data/state.json, plus
-- the last library in backend/data/library.json. It also keeps itself up to date from GitHub releases (updater.ps1,
-- see "Self-update"). backend/data/ is the user's: nothing here or in an update ever replaces it.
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

--- The plugin's own folder (plugin.json, backend\, bin\, .millennium\).
local function plugin_dir() return cli.dirname(backend_path()) end

local daemon_cache = nil

--- The daisy-daemon executable: the plugin's own bin\daisy-daemon.exe (release zips and install.ps1 put it there,
--- next to bin\daisy-app.exe), else (development setups) backend/daisy.json `daemon_path`, %DAISY_DAEMON%,
--- %LOCALAPPDATA%\daisy\daisy-daemon.exe, or the Ubisoft launcher's upc.exe when it is a Daisy build.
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

local job_status -- (defined with the install/uninstall jobs below)

--- `--install "<id>=<dir>"` for every install this plugin made into a folder the registry doesn't know, so
--- daisy-daemon lists them as installed and compares their build with the latest one (`update_available`).
local function tracked_install_args()
    local found = {}
    for key, ps in pairs(load_state().products) do
        local id = tonumber(key)
        local dir = ps.installed and type(ps.install_dir) == "string" and cli.install_dir(ps.install_dir) or nil
        if id and id > 0 and id == math.floor(id) and dir then found[#found + 1] = { id = id, dir = dir } end
    end
    table.sort(found, function(a, b) return a.id < b.id end)
    local parts = {}
    for _, t in ipairs(found) do parts[#parts + 1] = "--install " .. cli.cmd_quote(("%d=%s"):format(t.id, t.dir)) end
    return table.concat(parts, " ")
end

--- The Ubisoft library: `daisy-daemon library --json` (what the stored accounts own + what is installed, with
--- `update_available` for installs that aren't on the latest build). It signs every account in and asks demux, so it
--- takes a second or two per account; the last good answer is cached in backend/data/library.json and used when the
--- daemon can't answer (offline, say). Without `library` (an older daisy-daemon), installed games from `games --json`.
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

--- The game `id` in the last library daisy-daemon gave (backend/data/library.json), or nil.
local function cached_game(id)
    local cached = read_json(library_cache())
    for _, g in ipairs((cached and cached.games) or {}) do
        if tonumber(g.product_id) == id then return g, cached end
    end
    return nil, cached
end

-- ── Ubisoft accounts ─────────────────────────────────────────────────────────────────────────────────────────────
--
-- `daisy-daemon accounts --json` lists the stored accounts; `accounts default|remove <profile_id>` change them and
-- `login` adds one (Ubisoft's sign-in page in daisy-daemon's own window, started detached and polled). Every profile id
-- that reaches a command line is checked by cli.profile_id_ok (letters, digits, `-`) and must be a stored account.
-- products[id].account is the account chosen for a game several stored accounts own.

-- The last account list daisy-daemon gave. Launch / StartInstall / StartUpdate read it (`list_accounts(true)`) so they
-- don't wait on another daisy-daemon process; every uncached read (GetLibrary, GetAccounts, Set Default, Remove, the
-- end of a sign-in, SetGameAccount) refreshes it; AddAccount and Set Default / Remove drop it first.
local accounts_cache = nil

local function copy_accounts(list)
    local out = {}
    for i, a in ipairs(list) do out[i] = { profile_id = a.profile_id, display_name = a.display_name, default = a.default } end
    return out
end

--- The stored accounts ({ profile_id, display_name, default }), or nil and why not. `cached`: the last list, when
--- there is one, instead of asking daisy-daemon.
local function list_accounts(cached)
    -- While a sign-in window is open an account can appear at any moment, so ask daisy-daemon then.
    if cached and accounts_cache and not load_state().login then return copy_accounts(accounts_cache) end
    local a, e = daemon_json("accounts --json")
    if type(a) ~= "table" then return nil, e or "daisy-daemon gave no account list" end
    local out = {}
    for _, acct in ipairs(a) do
        if type(acct) == "table" and cli.profile_id_ok(acct.profile_id) then
            out[#out + 1] = {
                profile_id = acct.profile_id,
                display_name = tostring(acct.display_name or acct.username or acct.profile_id),
                default = acct.default and true or false,
            }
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

--- The account daisy-daemon should use for game `g` (a library entry): the stored accounts that own it, then the
--- one chosen for it (products[id].account), else the only owner, else the default account if it owns it, else the
--- first owner. nil when no stored account owns it (daisy-daemon then picks, as without this plugin).
local function account_for(g, ps, accounts)
    local owners = {}
    for _, p in ipairs((g and g.accounts) or {}) do
        if cli.profile_id_ok(p) and (accounts == nil or find_account(accounts, p)) then owners[#owners + 1] = p end
    end
    local function owns(p) for _, o in ipairs(owners) do if o == p then return true end end return false end
    if #owners == 0 then return nil end
    if ps.account and owns(ps.account) then return ps.account end
    if #owners == 1 then return owners[1] end
    for _, a in ipairs(accounts or {}) do
        if a.default and owns(a.profile_id) then return a.profile_id end
    end
    return owners[1]
end

--- `--account <profile_id>` for game `id` appended to `cmd`, when some stored account owns it.
local function add_account_arg(cmd, id, ps)
    local acct = account_for(cached_game(id), ps, list_accounts(true))
    if acct and cli.profile_id_ok(acct) then
        cmd[#cmd + 1] = "--account"; cmd[#cmd + 1] = acct
    end
    return acct
end

--- Everything the frontend needs to build the library: games, accounts, daemon.
function GetLibrary()
    local exe = daemon_path()
    local library, errors, source = {}, {}, nil
    local accounts = nil
    if exe then
        library, errors, source = fetch_library()
        accounts = list_accounts()
    end
    local catalog = read_json(backend_path("catalog.json")) or {}
    local games = cli.library_games(library, catalog)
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
        g.last_played = ps.last_played or 0
        g.playtime_minutes = ps.playtime_minutes or 0
        -- The account a launch/install/update uses; the frontend offers a choice only when 2+ stored accounts own it.
        g.account = account_for(g, ps, accounts)
        g.account_choice = (ps.account and g.account == ps.account) and ps.account or nil
    end
    return ok({ daemon = exe or "", games = games, accounts = accounts or {}, errors = errors, source = source or "daemon" })
end

--- Start `daisy-daemon run <product_id>` detached; returns its PID.
function Launch(args)
    local id = product_arg(args)
    if not id then return err("Launch: missing product_id") end
    local exe = daemon_path()
    if not exe then return err("daisy-daemon not found (set daemon_path in backend/daisy.json)") end
    local ps = product_state(id)
    if refresh_running(id, ps) then return ok({ pid = ps.pid, already_running = true }) end
    local run_args = { "run", tostring(id) }
    add_account_arg(run_args, id, ps)
    if ps.installed and type(ps.exe) == "string" and ps.exe ~= "" then
        -- An install of our own: daisy-daemon's registry lookup won't find it, so name the executable.
        run_args[#run_args + 1] = "--exe"; run_args[#run_args + 1] = ps.exe
    end
    local out = capture(cli.detached_spawn_command(exe, run_args, cli.dirname(exe)))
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

-- ── Install / update / uninstall jobs ────────────────────────────────────────────────────────────────────────────
--
-- `daisy-daemon install|update|uninstall <id> --json` runs in the background (cmd.exe started through Start-Process, so
-- nothing blocks this Lua thread), its NDJSON events going to backend/data/job-<id>.jsonl and stderr to job-<id>.err.
-- state.products[id].job = { kind, pid (the cmd.exe), start (its StartTime.ToFileTimeUtc(), a string), dir,
-- start_exe, started, cancelled, result, finished_at }. The process counts as the job only while that PID is a `cmd`
-- that started at exactly `start`: a PID Windows has since given to another process is dead to us and never killed.
-- An install into a folder the registry doesn't know (daisy-daemon can't write HKLM unelevated) is tracked here:
-- products[id].installed / install_dir / exe; `pending_dir` remembers an unfinished install's folder so the next
-- INSTALL resumes it (daisy-daemon picks its `.part` files up again).

local JOB_PROCESS = "cmd"
local JOB_HEAD_BYTES, JOB_TAIL_BYTES = 4096, 65536
local KEEP_FINISHED_SECONDS = 600

local function job_files(id)
    return backend_path("data", "job-" .. tostring(id) .. ".jsonl"), backend_path("data", "job-" .. tostring(id) .. ".err")
end

local function default_install_root()
    local s = load_state()
    if type(s.install_root) == "string" and s.install_root ~= "" then return s.install_root end
    local lad = utils.getenv("LOCALAPPDATA") or ""
    return fs.join(lad, "daisy", "games")
end

--- Whether the job's process is still the one we started: same PID, a `cmd`, and the recorded start time.
local function job_alive(job)
    if not job.pid or type(job.start) ~= "string" or job.start == "" then return false end
    return cli.process_is(capture(cli.process_check_command(job.pid)), JOB_PROCESS, job.start)
end

--- The start and the newest part of the job's NDJSON (at most JOB_HEAD_BYTES + JOB_TAIL_BYTES are read).
local function read_job_events(path)
    if not fs.exists(path) then return "" end
    local okr, text = pcall(cli.read_job_window, path, JOB_HEAD_BYTES, JOB_TAIL_BYTES)
    if okr and type(text) == "string" then return text end
    local okf, whole = pcall(utils.read_file, path) -- no io library: read it all
    return (okf and type(whole) == "string") and whole or ""
end

--- The library's `start_exe` for a product, from the last library daisy-daemon gave (backend/data/library.json):
--- relative to the install folder, never absolute or with `..`. nil when unknown.
local function library_start_exe(id)
    local cached = read_json(library_cache())
    for _, g in ipairs((cached and cached.games) or {}) do
        if tonumber(g.product_id) == id then
            local r = g.start_exe
            if type(r) ~= "string" or r == "" or r:find("..", 1, true) or r:match("^%a:") or r:match("^[\\/]") then return nil end
            return r
        end
    end
    return nil
end

local function read_text(path)
    if not fs.exists(path) then return "" end
    local okr, text = pcall(utils.read_file, path)
    return (okr and type(text) == "string") and text or ""
end

--- A finished (or failed, or cancelled) job: book its outcome in the product's state, once.
local function finalize_job(id, ps, status)
    local job = ps.job
    local f = status.finished
    if status.state == "finished" and job.kind == "install" then
        ps.installed = true
        ps.install_dir = (f and f.install_dir) or job.dir
        ps.exe = (job.start_exe and job.start_exe ~= "") and fs.join(ps.install_dir, job.start_exe) or nil
        ps.uninstalled, ps.pending_dir = nil, nil
        status.install_dir, status.exe = ps.install_dir, ps.exe
    elseif status.state == "finished" and job.kind == "update" then
        -- Still installed, now on the latest build: the cached library stops offering UPDATE right away (the next
        -- `library` reads the new build from uplay_install.state anyway).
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
    local alive = job_alive(job)
    local out, errf = job_files(id)
    local s = cli.job_summary(read_job_events(out), json.decode)
    local p, st = s.progress or {}, s.started or {}
    local status = {
        product_id = tonumber(id), kind = job.kind, started = job.started, pid = job.pid, running = alive,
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
    elseif alive then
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

local function start_job(id, ps, kind, args, extra)
    local exe = daemon_path()
    if not exe then return err("daisy-daemon not found (set daemon_path in backend/daisy.json)") end
    if not cli.cmd_arg_ok(exe) then return err("daisy-daemon's path contains a character cmd.exe can't take: " .. exe) end
    local out, errf = job_files(id)
    -- Empty a previous job's events now, so nothing stale is read before cmd.exe truncates the file itself.
    local data_dir = cli.dirname(out)
    if not fs.exists(data_dir) then fs.create_directories(data_dir) end
    utils.write_file(out, "")
    local okc, cmd = pcall(cli.job_spawn_command, exe, args, out, errf)
    if not okc then return err(cmd) end
    local text = capture(cmd)
    local pid, start = cli.parse_pid_start(text)
    if not pid then
        warn(("%s %d: no PID from Start-Process: %s"):format(kind, id, text))
        return err("could not start daisy-daemon " .. kind .. ": " .. text)
    end
    ps.job = { kind = kind, pid = pid, start = start, started = os.time() }
    for k, v in pairs(extra or {}) do ps.job[k] = v end
    save_state()
    log(("%s %d: daisy-daemon started in the background, pid %d"):format(kind, id, pid))
    return ok({ pid = pid, kind = kind, started = ps.job.started, install_dir = ps.job.dir })
end

--- What the install dialog starts from: { dir (this game's folder: an unfinished install's, else <root>\<name>),
--- root (the remembered parent folder), resumable }.
function GetInstallDefaults(args)
    local id = product_arg(args)
    if not id then return err("GetInstallDefaults: missing product_id") end
    local name = type(args) == "table" and args.name or nil
    local ps = product_state(id)
    local root = default_install_root()
    local resumable = type(ps.pending_dir) == "string" and ps.pending_dir ~= ""
    local dir = resumable and ps.pending_dir or fs.join(root, cli.safe_game_name(name, "Ubisoft " .. id))
    return ok({ dir = dir, root = root, resumable = resumable })
end

--- Start `daisy-daemon install <product_id> --dir <install_dir> --json` in the background. The game's executable once
--- installed comes from the library daisy-daemon gave (`start_exe`), never from the caller. The folder's parent
--- becomes the default root.
function StartInstall(args)
    local id = product_arg(args)
    if not id then return err("StartInstall: missing product_id") end
    local dir, why = cli.install_dir(type(args) == "table" and args.install_dir or nil)
    if not dir then return err(why) end
    local start_exe = library_start_exe(id)
    local ps = product_state(id)
    local running, current = job_running(id, ps)
    if running then
        if current.kind == "install" then return ok({ pid = current.pid, kind = "install", already_running = true, install_dir = current.install_dir }) end
        return err(current.kind == "update" and "Daisy is still updating this game." or "Daisy is still uninstalling this game.")
    end
    if refresh_running(id, ps) then return err("The game is running. Close it before installing.") end
    local s = load_state()
    s.install_root = cli.dirname(dir) ~= "" and cli.dirname(dir) or s.install_root
    ps.pending_dir = dir
    local cmd = { "install", tostring(id), "--dir", dir }
    add_account_arg(cmd, id, ps)
    cmd[#cmd + 1] = "--json"
    return start_job(id, ps, "install", cmd, { dir = dir, start_exe = start_exe })
end

--- Start `daisy-daemon update <product_id> [--dir <dir>] [--account <profile_id>] --json` in the background: brings
--- an installed game to the latest build (only what changed is downloaded). `--dir` for a folder this plugin installed
--- into; otherwise daisy-daemon finds the install itself. The game stays installed throughout.
function StartUpdate(args)
    local id = product_arg(args)
    if not id then return err("StartUpdate: missing product_id") end
    local ps = product_state(id)
    local running, current = job_running(id, ps)
    if running then
        if current.kind == "update" then return ok({ pid = current.pid, kind = "update", already_running = true, install_dir = current.install_dir }) end
        return err(current.kind == "install" and "Daisy is still installing this game." or "Daisy is still uninstalling this game.")
    end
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
    local where = dir or (g and type(g.install_dir) == "string" and g.install_dir) or nil
    return start_job(id, ps, "update", cmd, { dir = where })
end

--- Start `daisy-daemon uninstall <product_id> --json` in the background, with `--dir` for a folder this plugin
--- installed into (otherwise daisy-daemon finds the install itself).
function StartUninstall(args)
    local id = product_arg(args)
    if not id then return err("StartUninstall: missing product_id") end
    local ps = product_state(id)
    local running, current = job_running(id, ps)
    if running then
        if current.kind == "uninstall" then return ok({ pid = current.pid, kind = "uninstall", already_running = true }) end
        return err(("Daisy is still %s this game. Cancel the download first."):format(current.kind == "update" and "updating" or "installing"))
    end
    if refresh_running(id, ps) then return err("The game is running. Close it, then uninstall again.") end
    local cmd = { "uninstall", tostring(id) }
    if ps.installed and type(ps.install_dir) == "string" and cli.install_dir(ps.install_dir) then
        cmd[#cmd + 1] = "--dir"; cmd[#cmd + 1] = ps.install_dir
    end
    cmd[#cmd + 1] = "--json"
    return start_job(id, ps, "uninstall", cmd, { dir = ps.install_dir })
end

--- Stop a running install/uninstall: kills the job's process tree. An install's `.part` files stay where they are, so
--- the next StartInstall into the same folder resumes.
function CancelJob(args)
    local id = product_arg(args)
    if not id then return err("CancelJob: missing product_id") end
    local ps = product_state(id)
    local running, current = job_running(id, ps)
    if not running then return ok({ cancelled = false, job = current }) end
    -- Check again right before killing: only ever the process we started (PID + start time), never a PID's new owner.
    if not job_alive(ps.job) then return ok({ cancelled = false, job = job_status(id, ps) }) end
    capture(cli.taskkill_command(ps.job.pid))
    ps.job.cancelled = true
    save_state()
    local after = job_status(id, ps)
    return ok({ cancelled = after == nil or after.state ~= "running", resumable = current.kind == "install" or current.kind == "update", job = after })
end

--- The job of `product_id` ({ job = status|nil }), or every running or recently finished job ({ jobs = [...] }).
--- A status: { product_id, kind, state = running|finished|failed|cancelled, phase, percent, downloaded,
--- download_total, written, bytes_total, files_done, files_total, bps, install_dir, exe, warnings, failures, error }.
function GetJobStatus(args)
    local id = product_arg(args)
    if id then return ok({ job = job_status(id, product_state(id)) }) end
    local jobs = {}
    for key, ps in pairs(load_state().products) do
        local s = job_status(key, ps)
        if s then jobs[#jobs + 1] = s end
    end
    return ok({ jobs = jobs })
end

-- ── Account management ──────────────────────────────────────────────────────────────────────────────────────────

local LOGIN_GIVE_UP_SECONDS = 30 * 60

--- Whether the `login` started by AddAccount (state.login = { pid, start, process, started, before }) still runs.
local function login_alive(login)
    if type(login) ~= "table" or not login.pid or type(login.start) ~= "string" then return false end
    return cli.process_is(capture(cli.process_check_command(login.pid)), login.process or "daisy-daemon", login.start)
end

--- The stored accounts: { accounts = [{ profile_id, display_name, default }], adding (a sign-in window is open) }.
-- ── Account avatars ───────────────────────────────────────────────────────────────────────────────────────────────
--
-- Each account's picture from Ubisoft's avatar CDN, kept on disk (backend/data/avatars/<profile id>.txt, a data: URL)
-- with the time it was fetched in avatars/index.json. A saved picture is served without any download for
-- AVATAR_TTL; "no picture" is remembered for AVATAR_MISSING_TTL; while offline the old copy (however old) is
-- served and the CDN isn't asked again for AVATAR_OFFLINE_RETRY.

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

--- The saved picture of `p` (a data: URL), or nil.
local function saved_avatar(p)
    local f = avatar_file(p)
    if not fs.exists(f) then return nil end
    local s = utils.read_file(f)
    if cli.avatar_data_url_ok(s) then return s end
    return nil
end

--- `{ profile_id }` → { url } (a data: URL to show), or { missing = true } (show the initial instead). `offline` /
--- `stale` say a newer picture couldn't be fetched.
function GetAvatar(args)
    local p = profile_arg(args)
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
    if (avatar_offline_until[p] or 0) > now then
        local url = saved_avatar(p)
        return ok(url and { url = url, stale = true } or { missing = true, offline = true })
    end
    local result = cli.avatar_result(capture(cli.avatar_fetch_command(p, avatar_file(p))))
    if result == "ok" then
        local url = saved_avatar(p)
        if url then
            idx[p] = { checked = now }
            write_json(avatar_index_path(), idx)
            return ok({ url = url })
        end
        result = "missing"
    end
    if result == "missing" then
        idx[p] = { checked = now, missing = true }
        write_json(avatar_index_path(), idx)
        return ok({ missing = true })
    end
    warn(("GetAvatar: Ubisoft's avatar CDN didn't answer for %s"):format(p))
    avatar_offline_until[p] = now + AVATAR_OFFLINE_RETRY
    local url = saved_avatar(p)
    return ok(url and { url = url, stale = true } or { missing = true, offline = true })
end

function GetAccounts()
    if not daemon_path() then return err("daisy-daemon not found (set daemon_path in backend/daisy.json)") end
    local accounts, e = list_accounts()
    if not accounts then return err(e) end
    return ok({ accounts = accounts, adding = login_alive(load_state().login) })
end

--- Open Ubisoft's sign-in page (`daisy-daemon login`, its own window) without waiting for it; GetLoginStatus tells
--- when it is done. One at a time.
function AddAccount()
    local exe = daemon_path()
    if not exe then return err("daisy-daemon not found (set daemon_path in backend/daisy.json)") end
    if not cli.cmd_arg_ok(exe) then return err("daisy-daemon's path contains a character cmd.exe can't take: " .. exe) end
    local s = load_state()
    if login_alive(s.login) then return ok({ already_running = true, pid = s.login.pid }) end
    local before = {}
    for _, a in ipairs(list_accounts() or {}) do before[#before + 1] = a.profile_id end
    local text = capture(cli.login_spawn_command(exe))
    local pid, start = cli.parse_pid_start(text)
    if not pid then
        warn("AddAccount: no PID from Start-Process: " .. text)
        return err("could not open the Ubisoft sign-in window: " .. text)
    end
    s.login = { pid = pid, start = start, process = cli.process_name(exe), started = os.time(), before = before }
    save_state()
    accounts_cache = nil -- the sign-in window may add an account at any moment
    log(("AddAccount: daisy-daemon login started, pid %d"):format(pid))
    return ok({ pid = pid, started = s.login.started })
end

--- How the sign-in AddAccount opened is going: { state = none|running|finished, added = [new accounts], accounts }.
--- "finished" once the window has closed, whether or not an account was added (`added` says).
function GetLoginStatus()
    local s = load_state()
    local login = s.login
    if type(login) ~= "table" then return ok({ state = "none" }) end
    if login_alive(login) then
        if os.time() - (login.started or 0) < LOGIN_GIVE_UP_SECONDS then return ok({ state = "running", started = login.started }) end
        -- A window left open for half an hour: stop it (only if it's still the process we started).
        if login_alive(login) then capture(cli.taskkill_command(login.pid)) end
    end
    s.login = nil
    save_state()
    local accounts = list_accounts() or {}
    local had, added = {}, {}
    for _, p in ipairs(login.before or {}) do had[p] = true end
    for _, a in ipairs(accounts) do
        if not had[a.profile_id] then added[#added + 1] = a end
    end
    log(("AddAccount: sign-in window closed, %d account(s) added"):format(#added))
    return ok({ state = "finished", added = added, accounts = accounts })
end

--- `daisy-daemon accounts default|remove <profile_id>` for a stored account; returns the accounts afterwards.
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
function SetDefaultAccount(args)
    local accounts, e, out = account_command("default", args)
    if not accounts then return err(e) end
    local a = find_account(accounts, profile_arg(args))
    if not (a and a.default) then return err("daisy-daemon didn't change the default account: " .. tostring(out):sub(1, 200)) end
    return ok({ accounts = accounts })
end

--- Forget a stored account and its saved sign-in; games that were set to play under it go back to the default.
function RemoveAccount(args)
    local accounts, e, out = account_command("remove", args)
    if not accounts then return err(e) end
    local p = profile_arg(args)
    if find_account(accounts, p) then return err("daisy-daemon didn't remove the account: " .. tostring(out):sub(1, 200)) end
    for _, ps in pairs(load_state().products) do
        if ps.account == p then ps.account = nil end
    end
    save_state()
    return ok({ accounts = accounts })
end

--- Choose which stored account plays `product_id` (one of the accounts that own it); an empty profile_id goes back to
--- the automatic choice. Returns { account } (the account now used).
function SetGameAccount(args)
    local id = product_arg(args)
    if not id then return err("SetGameAccount: missing product_id") end
    local ps = product_state(id)
    local raw = type(args) == "table" and args.profile_id or nil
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

-- ── Replace Ubisoft Connect ───────────────────────────────────────────────────────────────────────────────────────
--
-- The settings panel's "Replace Ubisoft Connect" switch. Its state is `daisy-daemon setup --status --json`
-- (read-only, no administrator needed): `active` when Ubisoft's launcher InstallDir points at Daisy's runtime.
-- Flipping it runs `daisy-daemon setup --json` (on) or `setup --restore --json` (off, which puts the original
-- InstallDir back) as administrator through backend\runtime_setup.ps1, started detached so the Lua VM never waits on
-- the UAC prompt. The script reports in backend\data\runtime-job.json; GetRuntimeJobStatus reads it (and whether the
-- script still runs) and, once it is done, the switch's new state. A cancelled UAC prompt or a failed setup leaves
-- InstallDir as it was, and the status read afterwards says so.

local RUNTIME_GIVE_UP_SECONDS = 20 * 60 -- setup downloads the runtime from Ubisoft's CDN
local RUNTIME_JOB_STATES = { waiting = true, running = true, finished = true, cancelled = true, error = true }

local function runtime_job_file() return backend_path("data", "runtime-job.json") end

--- The switch's state from `setup --status --json`: { active, ready, problem? }, or nil and why not.
local function runtime_status()
    local data, e = daemon_json("setup --status --json")
    if not data then return nil, e end
    if data.ok ~= true or type(data.status) ~= "table" then
        local m = type(data.error) == "table" and data.error.message or nil
        return nil, "daisy-daemon couldn't read the launcher setup: " .. tostring(m or "no status"):sub(1, 200)
    end
    local st = data.status
    local r = { active = st.active == true, ready = st.runtime_ready == true }
    if r.active and not r.ready then
        r.problem = "Some of Daisy's runtime files are missing or changed. Turn this off and on again to repair them."
    end
    return r
end

local function runtime_job_alive(j)
    if type(j) ~= "table" or not j.pid or type(j.start) ~= "string" then return false end
    return cli.process_is(capture(cli.process_check_command(j.pid)), JOB_PROCESS, j.start)
end

--- backend\data\runtime-job.json, keeping only well-formed fields.
local function read_runtime_job()
    local j = read_json(runtime_job_file())
    if type(j) ~= "table" or not RUNTIME_JOB_STATES[j.state] then return nil end
    local out = { state = j.state }
    if j.action == "enable" or j.action == "restore" then out.action = j.action end
    local code = tonumber(j.exit_code)
    if code and code == math.floor(code) then out.exit_code = code end
    if type(j.error) == "string" then out.error = j.error:gsub("%c", " "):sub(1, 200) end
    return out
end

--- Whether "Replace Ubisoft Connect" is on: { active, ready, problem?, job = { state = running, phase } | nil }.
function GetRuntimeStatus()
    if not daemon_path() then return err("daisy-daemon not found (set daemon_path in backend/daisy.json)") end
    local r, e = runtime_status()
    if not r then return err(e) end
    local s = load_state()
    if s.runtime_job and runtime_job_alive(s.runtime_job) then
        local j = read_runtime_job()
        r.job = { state = "running", action = s.runtime_job.action, phase = (j and j.state == "running") and "working" or "approval" }
    end
    return ok(r)
end

--- Turn "Replace Ubisoft Connect" on ({ enabled = true }) or off ({ enabled = false }): starts the administrator step
--- and returns at once ({ started, action }); GetRuntimeJobStatus follows it. One at a time.
function SetRuntimeEnabled(args)
    local enabled = nil -- (not `type(args) == "table" and args.enabled or nil`: that turns false into nil)
    if type(args) == "table" then enabled = args.enabled end
    if enabled ~= true and enabled ~= false then return err("SetRuntimeEnabled: `enabled` must be true or false") end
    local action = enabled and "enable" or "restore"
    local s = load_state()
    if s.runtime_job and runtime_job_alive(s.runtime_job) then return ok({ already_running = true, action = s.runtime_job.action }) end
    local exe = daemon_path()
    if not exe then return err("daisy-daemon not found (set daemon_path in backend/daisy.json)") end
    local script = backend_path("runtime_setup.ps1")
    if not fs.exists(script) then return err("backend\\runtime_setup.ps1 is missing") end
    local job, out, errf = runtime_job_file(), backend_path("data", "runtime-setup.log"), backend_path("data", "runtime-setup.err")
    for _, p in ipairs({ exe, script, job, out, errf }) do
        if not cli.cmd_arg_ok(p) then return err("a path contains a character cmd.exe can't take: " .. p) end
    end
    local data = backend_path("data")
    if not fs.exists(data) then fs.create_directories(data) end
    if fs.exists(job) then pcall(utils.write_file, job, "{}") end -- no earlier outcome may pass for this one's
    local text = capture(cli.runtime_setup_spawn_command(script, exe, action, job, out, errf))
    local pid, start = cli.parse_pid_start(text)
    if not pid then
        warn("SetRuntimeEnabled: no PID from Start-Process: " .. text)
        return err("could not start the administrator step")
    end
    s.runtime_job = { pid = pid, start = start, started = os.time(), action = action }
    save_state()
    log(("SetRuntimeEnabled: %s (pid %d), waiting for administrator approval"):format(action, pid))
    return ok({ started = true, action = action })
end

--- How the step SetRuntimeEnabled started is going: { state = none } | { state = running, phase = approval|working }
--- | { state = finished, action, succeeded, cancelled?, error?, status? } (status: GetRuntimeStatus's fields, read
--- afresh). (`ok` is the call's own envelope, true whenever the answer is well-formed.)
function GetRuntimeJobStatus()
    local s = load_state()
    local j = s.runtime_job
    if type(j) ~= "table" then return ok({ state = "none" }) end
    local result = read_runtime_job()
    if runtime_job_alive(j) then
        if os.time() - (tonumber(j.started) or 0) < RUNTIME_GIVE_UP_SECONDS then
            return ok({ state = "running", action = j.action, phase = (result and result.state == "running") and "working" or "approval" })
        end
        warn("GetRuntimeJobStatus: the administrator step has run for 20 minutes; no longer waiting for it")
        if runtime_job_alive(j) then capture(cli.taskkill_command(j.pid)) end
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
    if st then
        r.status = st
    elseif r.succeeded then
        r.error = e
    end
    log(("SetRuntimeEnabled: %s %s"):format(tostring(j.action), r.succeeded and "done" or (r.cancelled and "cancelled at the UAC prompt" or ("failed: " .. tostring(r.error)))))
    return ok(r)
end

-- ── Self-update ───────────────────────────────────────────────────────────────────────────────────────────────────
--
-- Releases come from the GitHub repo hardcoded here and in updater.ps1 (no setting can point them elsewhere).
-- CheckForUpdates (the frontend calls it once after Steam starts) runs backend\updater.ps1 detached and hidden, at
-- most once every UPDATE_INTERVAL; the script checks, downloads, verifies (SHA256) and swaps in a newer release by
-- itself and reports in backend\data\update-status.json. GetUpdateStatus reads that (and whether the script still
-- runs); `updated` is true once per version, when the frontend should offer RestartSteam.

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

local function updater_alive(u)
    if type(u) ~= "table" or not u.pid or type(u.start) ~= "string" then return false end
    return cli.process_is(capture(cli.process_check_command(u.pid)), JOB_PROCESS, u.start)
end

--- backend\data\update-status.json, keeping only well-formed fields.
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

--- Start a background update check (and update) unless one ran in the last UPDATE_INTERVAL or is running.
--- { started, pid } | { throttled, next_check } | { running }.
function CheckForUpdates()
    local s = load_state()
    local now = os.time()
    if s.updater and updater_alive(s.updater) then return ok({ running = true }) end
    local last = tonumber(s.update_checked_at)
    if last and last <= now and now - last < UPDATE_INTERVAL then
        return ok({ throttled = true, next_check = last + UPDATE_INTERVAL })
    end
    if not installed_version() then return err("plugin.json has no X.Y.Z version") end
    local script, dir = backend_path("updater.ps1"), plugin_dir()
    if not fs.exists(script) then return err("backend\\updater.ps1 is missing") end
    if not (cli.cmd_arg_ok(script) and cli.cmd_arg_ok(dir)) then return err("the plugin's path contains a character cmd.exe can't take: " .. dir) end
    local data = backend_path("data")
    if not fs.exists(data) then fs.create_directories(data) end
    local text = capture(cli.updater_spawn_command(script, dir, backend_path("data", "update.log"), backend_path("data", "update.err")))
    local pid, start = cli.parse_pid_start(text)
    if not pid then
        warn("CheckForUpdates: no PID from Start-Process: " .. text)
        return err("could not start the updater")
    end
    s.update_checked_at = now
    s.updater = { pid = pid, start = start, started = now }
    save_state()
    log(("CheckForUpdates: checking %s for a release newer than v%s (pid %d)"):format(UPDATE_REPO, installed_version(), pid))
    return ok({ started = true, pid = pid })
end

--- { running, state = checking|current|updated|error, current (installed version), latest / version, error,
--- updated }: `updated` is true (once per version) when a newer version was installed and Steam hasn't been restarted
--- since.
function GetUpdateStatus()
    local s = load_state()
    local running = false
    if s.updater then
        running = updater_alive(s.updater)
        if running and os.time() - (tonumber(s.updater.started) or 0) > UPDATER_GIVE_UP_SECONDS then
            warn("GetUpdateStatus: the updater has run for 15 minutes; stopping it")
            if updater_alive(s.updater) then capture(cli.taskkill_command(s.updater.pid)) end
            running = false
        end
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
        -- Already running that version (Steam was restarted before the prompt): nothing to offer.
        r.updated = st.version ~= loaded_version
    end
    return ok(r)
end

--- Restart Steam (to load an installed update): backend\restart_steam.cmd, detached, asks Steam to shut down, waits
--- for it to exit and starts it again.
function RestartSteam()
    local script = backend_path("restart_steam.cmd")
    if not fs.exists(script) then return err("backend\\restart_steam.cmd is missing") end
    if not cli.cmd_arg_ok(script) then return err("the plugin's path contains a character cmd.exe can't take: " .. script) end
    local data = backend_path("data")
    if not fs.exists(data) then fs.create_directories(data) end
    local text = capture(cli.job_spawn_command(script, {}, backend_path("data", "restart-steam.log"), backend_path("data", "restart-steam.err")))
    local pid = cli.parse_pid_start(text)
    if not pid then
        warn("RestartSteam: no PID from Start-Process: " .. text)
        return err("could not start restart_steam.cmd")
    end
    log(("RestartSteam: restarting Steam (pid %d)"):format(pid))
    return ok({ started = true })
end

--- Frontend log lines end up in Millennium's log for this plugin.
function Log(args)
    local msg = type(args) == "table" and (args.message or "") or tostring(args or "")
    log("[frontend] " .. tostring(msg))
    return ok()
end

-- ── Lifecycle ───────────────────────────────────────────────────────────────────────────────────────────────────

local function on_load()
    loaded_version = installed_version()
    log(("loading v%s, Millennium %s"):format(tostring(loaded_version), tostring(millennium.version and millennium.version() or "?")))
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
