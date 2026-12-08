-- Pure helpers for daisy-daemon's command line: JSON output, quoting, command building, the library mapping. No
-- Millennium modules here, so this runs under any Lua 5.1/LuaJIT (see tests/test_backend.py).

local M = {}

local function lines(text)
    local out = {}
    for line in (text .. "\n"):gmatch("(.-)\r?\n") do out[#out + 1] = line end
    return out
end

--- The JSON document in a `--json` command's stdout: from the first line starting with `{` or `[` to the end (a stray
--- log line before it is skipped). nil if there is none.
function M.json_payload(text)
    for _, line in ipairs(lines(text or "")) do
        local s = line:match("^%s*([%[{].*)$")
        if s then return (text:sub(text:find(s, 1, true)):gsub("%s+$", "")) end
    end
    return nil
end

local ART_FROM_UBISOFT = { capsule = "thumb_image", hero = "background_image", logo = "logo_image", icon = "icon_image" }

--- The frontend's games from `library --json`, with catalog.json overrides. Each keeps daisy-daemon's fields and gains
--- `developer` (the publisher) and `art` (Ubisoft's images, only for games without a Steam counterpart). A catalog
--- entry may override name / steam_app_id / developer / art, or `hidden = true`; it adds no games.
function M.library_games(library_games, catalog)
    local products = (catalog and catalog.products) or {}
    local out = {}
    for _, g in ipairs(library_games or {}) do
        local id = tonumber(g.product_id)
        local o = products[tostring(id)] or {}
        if id and not o.hidden then
            local game = {}
            for k, v in pairs(g) do game[k] = v end
            game.product_id, game.installed, game.owned = id, g.installed and true or false, g.owned ~= false
            if o.name then game.name = o.name end
            local steam = o.steam_app_id or o.steam_art_appid -- (the old key name)
            if steam ~= nil then game.steam_app_id = tonumber(steam) end
            game.developer = o.developer or g.publisher
            local art = {}
            if not game.steam_app_id then
                for key, field in pairs(ART_FROM_UBISOFT) do
                    if type(g[field]) == "string" and g[field] ~= "" then art[key] = g[field] end
                end
            end
            for k, v in pairs(o.art or {}) do art[k] = v end
            if next(art) then game.art = art end
            out[#out + 1] = game
        end
    end
    return out
end

--- Installed games (`games --json`) shaped like `library --json` games, for an older or failing `library`.
function M.installed_as_library(installed)
    local out = {}
    for _, g in ipairs(installed or {}) do
        out[#out + 1] = { product_id = g.product_id, name = g.name, installed = true, owned = false,
            install_dir = g.install_dir, exe = g.exe, platform = "ubisoft", accounts = {} }
    end
    return out
end

-- ── Quoting ──────────────────────────────────────────────────────────────────────────────────────────────────────

-- PowerShell ends a '…' string at ' and at U+2018..U+201B too (‘ ’ ‚ ‛), so ps_quote doubles every one of them.
local PS_SINGLE_QUOTES = { "'", "\226\128\152", "\226\128\153", "\226\128\154", "\226\128\155" }

function M.ps_quote(s)
    s = tostring(s)
    for _, q in ipairs(PS_SINGLE_QUOTES) do s = s:gsub(q, q .. q) end
    return "'" .. s .. "'"
end

function M.has_curly_quote(s) return tostring(s):find("\226\128[\152-\155]") ~= nil end

--- `s` as a cmd.exe double-quoted argument (paths can't contain `"`; reject them anyway).
function M.cmd_quote(s)
    s = tostring(s)
    assert(not s:find('"', 1, true), "argument contains a double quote")
    return '"' .. s .. '"'
end

--- Whether `s` can be a double-quoted cmd.exe argument: no `"`, no `%` (expanded even inside quotes), no control
--- characters.
function M.cmd_arg_ok(s)
    s = tostring(s)
    return s ~= "" and not s:find('["%%%c]')
end

--- `s` as one argument of a Windows command line, the way CommandLineToArgvW / the MSVC and Rust runtimes split it:
--- bare when it has no space, tab or `"`; else quoted, with backslashes doubled only before a `"` or the closing
--- quote. No shell reads it, so `&`, `!`, `%`, `^` and curly quotes are plain characters.
function M.argv_quote(s)
    s = tostring(s)
    if s ~= "" and not s:find('[ \t\n\v"]') then return s end
    local out, bs = { '"' }, 0
    for i = 1, #s do
        local c = s:sub(i, i)
        if c == "\\" then
            bs = bs + 1
        else
            out[#out + 1] = string.rep("\\", c == '"' and bs * 2 + 1 or bs) .. c
            bs = 0
        end
    end
    out[#out + 1] = string.rep("\\", bs * 2) .. '"'
    return table.concat(out)
end

--- The CreateProcessW command line for `exe args...` (argv[0] is the quoted path; a path can't contain `"`).
function M.command_line(exe, args)
    exe = tostring(exe)
    assert(exe ~= "" and not exe:find('["%z]'), "path not allowed")
    local parts = { '"' .. exe .. '"' }
    for _, a in ipairs(args or {}) do
        assert(not tostring(a):find("%z"), "argument contains NUL")
        parts[#parts + 1] = M.argv_quote(a)
    end
    return table.concat(parts, " ")
end

--- `s` (UTF-8) as UTF-16LE, what `-EncodedCommand` expects. Invalid bytes become U+FFFD.
function M.utf16le(s)
    local out, i, n = {}, 1, #s
    local function unit(u) out[#out + 1] = string.char(u % 256, math.floor(u / 256)) end
    while i <= n do
        local c = s:byte(i)
        local cp, len = 0xFFFD, 1
        if c < 0x80 then cp = c
        elseif c >= 0xC2 and c < 0xE0 and i + 1 <= n then cp, len = (c - 0xC0) * 64 + (s:byte(i + 1) - 0x80), 2
        elseif c >= 0xE0 and c < 0xF0 and i + 2 <= n then
            cp, len = ((c - 0xE0) * 64 + (s:byte(i + 1) - 0x80)) * 64 + (s:byte(i + 2) - 0x80), 3
        elseif c >= 0xF0 and c < 0xF5 and i + 3 <= n then
            cp, len = (((c - 0xF0) * 64 + (s:byte(i + 1) - 0x80)) * 64 + (s:byte(i + 2) - 0x80)) * 64 + (s:byte(i + 3) - 0x80), 4
        end
        if cp >= 0x10000 then
            cp = cp - 0x10000
            unit(0xD800 + math.floor(cp / 1024)); unit(0xDC00 + cp % 1024)
        else
            unit(cp)
        end
        i = i + len
    end
    return table.concat(out)
end

local B64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"

function M.base64(bytes)
    local out = {}
    for i = 1, #bytes, 3 do
        local a, b, c = bytes:byte(i, i + 2)
        local v = a * 65536 + (b or 0) * 256 + (c or 0)
        local q = {}
        for k = 4, 1, -1 do q[k] = v % 64; v = math.floor(v / 64) end
        out[#out + 1] = B64:sub(q[1] + 1, q[1] + 1) .. B64:sub(q[2] + 1, q[2] + 1)
            .. (b and B64:sub(q[3] + 1, q[3] + 1) or "=") .. (c and B64:sub(q[4] + 1, q[4] + 1) or "=")
    end
    return table.concat(out)
end

--- A cmd.exe command line running PowerShell `script` as `-EncodedCommand`, so no quoting can break it.
function M.encoded_powershell(script)
    return "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -EncodedCommand "
        .. M.base64(M.utf16le(script))
end

-- ── Detached processes ───────────────────────────────────────────────────────────────────────────────────────────
--
-- Millennium's utils.exec runs `cmd.exe /c <cmd>` and reads stdout to EOF, so a child that inherits the pipe blocks
-- the Lua VM for its whole lifetime. Start-Process goes through ShellExecuteEx (no inherited handles) and returns at
-- once. Every spawn prints "<pid> <start>": the PID and StartTime.ToFileTimeUtc(), which together tell our process
-- apart from a later one that reuses the PID (see process_is).

--- `args` as the argument part of a Windows command line (argv_quote each, space-separated: what CommandLineToArgvW
--- and the MSVC / Rust runtimes split back into exactly `args`). The same rules as win32.lua's CreateProcessW.
function M.argv_line(args)
    local parts = {}
    for i, a in ipairs(args or {}) do
        assert(not tostring(a):find("%z"), "argument contains NUL")
        parts[i] = M.argv_quote(a)
    end
    return table.concat(parts, " ")
end

--- Start-Process with `line` (the argument part of the command line, used verbatim) as ONE -ArgumentList string.
--- Given several strings, Windows PowerShell 5.1 joins them with spaces without quoting, so `'--dir','C:\a b'` would
--- reach the child as two arguments.
local function start_process(file_expr, line, exe, visible, after)
    local dir = M.dirname(exe)
    return M.encoded_powershell("$p = Start-Process -FilePath " .. file_expr
        .. (line ~= "" and (" -ArgumentList " .. M.ps_quote(line)) or "")
        .. " -WorkingDirectory " .. M.ps_quote(dir ~= "" and dir or ".")
        .. (visible and "" or " -WindowStyle Hidden")
        .. " -PassThru; " .. (after or "[string]$p.Id + ' ' + $p.StartTime.ToFileTimeUtc()"))
end

--- Run `exe args...` hidden and wait at most `timeout_ms`: prints "exit <code>", or "timeout <pid>" (left running).
--- (win32.run without the FFI; PowerShell's own start-up comes on top.)
function M.run_wait_command(exe, args, timeout_ms)
    local ms = math.floor(tonumber(timeout_ms))
    assert(ms >= 0, "bad timeout")
    return start_process(M.ps_quote(exe), M.argv_line(args), exe, false, "$null = $p.Handle; if ($p.WaitForExit(" .. ms
        .. ")) { 'exit ' + $p.ExitCode } else { 'timeout ' + $p.Id }")
end

--- run_wait_command's answer: the exit code, or nil.
function M.run_wait_exit_code(text)
    for _, line in ipairs(lines(text or "")) do
        local code = line:match("^%s*exit%s+(%-?%d+)%s*$")
        if code then return tonumber(code) end
    end
    return nil
end

--- Start `exe args...` detached, in exe's folder, hidden unless `visible`; prints "<pid> <start>".
function M.spawn_command(exe, args, visible)
    return start_process(M.ps_quote(exe), M.argv_line(args), exe, visible)
end

--- Start `"exe" args... > out_file 2> err_file` in the background through cmd.exe; prints "<pid> <start>" of that
--- cmd.exe, which lives exactly as long as the job (killing its tree stops it). `/s /c "<line>"` strips just the outer
--- quotes, `/v:off` keeps a `!` in a path literal, `/d` skips AutoRun.
function M.job_spawn_command(exe, args, out_file, err_file)
    local parts = { M.cmd_quote(exe) }
    for _, a in ipairs(args or {}) do
        assert(M.cmd_arg_ok(a), "argument not allowed: " .. tostring(a))
        parts[#parts + 1] = M.cmd_quote(a)
    end
    assert(M.cmd_arg_ok(exe) and M.cmd_arg_ok(out_file) and M.cmd_arg_ok(err_file), "path not allowed")
    local line = '/d /s /v:off /c "' .. table.concat(parts, " ") .. " > " .. M.cmd_quote(out_file) .. " 2> " .. M.cmd_quote(err_file) .. '"'
    return start_process("$env:ComSpec", line, exe) -- (cmd.exe reads its own command line: verbatim)
end

--- job_spawn_command for a PowerShell script file (`-File script args...`).
function M.ps_file_command(script, args, out_file, err_file)
    local all = { "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden", "-File", script }
    for _, a in ipairs(args or {}) do all[#all + 1] = a end
    return M.job_spawn_command("powershell.exe", all, out_file, err_file)
end

--- runtime_setup.ps1 running daisy-daemon `exe` elevated: `setup` (action "enable") or `setup --restore` ("restore").
--- With `listen_pid` (restore only), the script starts `listen --watch-pid <listen_pid>` again if the restore doesn't
--- happen (UAC declined, a failure): main.lua stops the listener first, and nobody may be watching the outcome.
function M.runtime_setup_spawn_command(script, exe, action, job_file, out_file, err_file, listen_pid, steam_id)
    assert(action == "enable" or action == "restore", "bad action")
    local args = { "-Daemon", exe, "-Action", action, "-JobFile", job_file }
    if listen_pid ~= nil then
        assert(action == "restore", "only a restore restarts the listener")
        args[#args + 1] = "-ListenWatchPid"
        args[#args + 1] = M.listen_args(listen_pid)[3]
        if M.steam_id_ok(steam_id) then args[#args + 1] = "-ListenSteamId"; args[#args + 1] = steam_id end
    end
    return M.ps_file_command(script, args, out_file, err_file)
end

--- The "<pid> <start>" a spawn printed: the PID (a number) and the start time (a string: a FILETIME is past what a
--- Lua number holds exactly). nil if there is none.
function M.parse_pid_start(text)
    for _, line in ipairs(lines(text or "")) do
        local pid, start = line:match("^%s*(%d+)%s+(%d+)%s*$")
        if pid then return tonumber(pid), start end
    end
    return nil
end

--- The process name Get-Process reports for what Start-Process started from `exe` (a .cmd/.bat runs in `cmd`).
function M.process_name(exe)
    local base = M.basename(exe)
    if base:lower():match("%.cmd$") or base:lower():match("%.bat$") then return "cmd" end
    return (base:gsub("%.[eE][xX][eE]$", ""))
end

--- A command printing "<process name> <StartTime.ToFileTimeUtc()>" for `pid`, or nothing.
function M.process_check_command(pid)
    return M.encoded_powershell("$p = Get-Process -Id " .. math.floor(tonumber(pid))
        .. " -ErrorAction SilentlyContinue; if ($p) { $p.ProcessName + ' ' + $p.StartTime.ToFileTimeUtc() }")
end

--- Whether process_check_command's output shows a process named `name` (case-insensitive) that started at exactly
--- `start`: the one we spawned, not another that got its PID later.
function M.process_is(text, name, start)
    if start == nil or start == "" then return false end
    for _, line in ipairs(lines(text or "")) do
        local n, s = line:match("^%s*(%S+)%s+(%d+)%s*$")
        if n then return n:lower() == tostring(name):lower() and s == tostring(start) end
    end
    return false
end

function M.taskkill_command(pid) return "taskkill /PID " .. math.floor(tonumber(pid)) .. " /T /F" end

--- A command printing the PID of the nearest process named `image` (e.g. "steam.exe") among PowerShell itself and its
--- ancestors (PowerShell → cmd.exe → this Lua VM → …), or nothing. Each parent must be older than its child, else its
--- PID was reused. The FFI's win32.ancestor does the same without PowerShell.
function M.ancestor_command(image)
    image = tostring(image)
    assert(image:match("^[%w][%w._-]*$"), "bad image name")
    return M.encoded_powershell("$p = $PID; $t = $null; for ($i = 0; $i -lt 16; $i++) { "
        .. "$w = Get-CimInstance Win32_Process -Filter \"ProcessId=$p\"; "
        .. "if (-not $w -or ($t -and $w.CreationDate -gt $t)) { break }; "
        .. "if ($w.Name -ieq " .. M.ps_quote(image) .. ") { [string]$p; break }; "
        .. "$t = $w.CreationDate; $p = $w.ParentProcessId }")
end

-- ── The dormant listener (`daisy-daemon listen`) ────────────────────────────────────────────────────────────────

--- `listen --watch-pid <steam_pid> [--steam-id <steamid64>]`: start the listener, which exits by itself with that
--- process. A missing or malformed `steam_id` is left out (the listener then works without it), never an error.
function M.listen_args(steam_pid, steam_id)
    local pid = tonumber(steam_pid)
    assert(pid and pid > 0 and pid <= 0xFFFFFFFF and pid == math.floor(pid), "bad Steam PID")
    local args = { "listen", "--watch-pid", ("%d"):format(pid) }
    if M.steam_id_ok(steam_id) then args[#args + 1] = "--steam-id"; args[#args + 1] = steam_id end
    return args
end

-- ── Steam accounts and per-Steam-user account preferences ─────────────────────────────────────────────────────

--- A SteamID64: decimal digits, no leading zero, at most 2^64-1. (Only digits ever reach a command line.)
function M.steam_id_ok(s)
    if type(s) ~= "string" or not s:match("^[1-9]%d*$") or #s > 20 then return false end
    return #s < 20 or s <= "18446744073709551615"
end

--- A Valve KeyValues text (loginusers.vdf): nested tables of "key" "value" / "key" { ... }; nil if malformed.
function M.parse_vdf(text)
    if type(text) ~= "string" then return nil end
    local pos, n = 1, #text
    local function token()
        while pos <= n do
            local c = text:sub(pos, pos)
            if c:match("%s") then
                pos = pos + 1
            elseif text:sub(pos, pos + 1) == "//" then
                pos = (text:find("\n", pos, true) or n) + 1
            else
                break
            end
        end
        if pos > n then return nil end
        local c = text:sub(pos, pos)
        if c == "{" or c == "}" then pos = pos + 1; return c end
        if c ~= '"' then return false end -- (unquoted tokens don't occur in loginusers.vdf)
        local out, i = {}, pos + 1
        while i <= n do
            local ch = text:sub(i, i)
            if ch == "\\" and i < n then
                out[#out + 1] = text:sub(i + 1, i + 1); i = i + 2
            elseif ch == '"' then
                pos = i + 1
                return { s = table.concat(out) }
            else
                out[#out + 1] = ch; i = i + 1
            end
        end
        return false
    end
    local function block(depth)
        if depth > 16 then return nil end
        local t = {}
        while true do
            local k = token()
            if k == nil then return depth == 0 and t or nil end
            if k == "}" then return depth > 0 and t or nil end
            if type(k) ~= "table" then return nil end
            local v = token()
            if v == "{" then
                v = block(depth + 1)
                if v == nil then return nil end
                t[k.s] = v
            elseif type(v) == "table" then
                t[k.s] = v.s
            else
                return nil
            end
        end
    end
    return block(0)
end

local function field(t, name) -- a KeyValues key, case-insensitively
    if type(t) ~= "table" then return nil end
    for k, v in pairs(t) do
        if type(k) == "string" and k:lower() == name:lower() then return v end
    end
    return nil
end

--- The SteamID64 of loginusers.vdf's most recent user ("MostRecent" "1"; the newest Timestamp if several), or nil.
function M.loginusers_steam_id(text)
    local users = field(M.parse_vdf(text), "users")
    if type(users) ~= "table" then return nil end
    local best, best_ts = nil, -1
    for id, u in pairs(users) do
        if M.steam_id_ok(id) and type(u) == "table" and field(u, "MostRecent") == "1" then
            local ts = tonumber(field(u, "Timestamp")) or 0
            if ts > best_ts or (ts == best_ts and best and id < best) then best, best_ts = id, ts end
        end
    end
    return best
end

local function product_id_ok(id)
    local n = tonumber(id)
    return n ~= nil and n > 0 and n <= 0x7FFFFFFF and n == math.floor(n), n
end

--- `accounts prefer <product_id> <profile_id> [--steam-id <id>]`, or with profile_id nil `... --clear`: which stored
--- account plays a Steam-owned Ubisoft game (`listen` uses it when Steam starts the game).
function M.prefer_args(product_id, profile_id, steam_id)
    local okp, n = product_id_ok(product_id)
    assert(okp, "bad product id")
    local args = { "accounts", "prefer", ("%d"):format(n) }
    if profile_id == nil then
        args[#args + 1] = "--clear"
    else
        assert(M.profile_id_ok(profile_id), "bad profile id")
        args[#args + 1] = profile_id
    end
    if M.steam_id_ok(steam_id) then args[#args + 1] = "--steam-id"; args[#args + 1] = steam_id end
    return args
end

--- `accounts prefer --list [--steam-id <id>] --json`.
function M.prefer_list_args(steam_id)
    local args = { "accounts", "prefer", "--list" }
    if M.steam_id_ok(steam_id) then args[#args + 1] = "--steam-id"; args[#args + 1] = steam_id end
    args[#args + 1] = "--json"
    return args
end

--- `accounts prefer --list --json`'s answer as { [product_id] = profile_id }, keeping only well-formed pairs. Takes a
--- list of { product_id, profile_id } or a { "<product_id>": "<profile_id>" | { profile_id } } map, either one bare
--- or under `preferences`. nil if it is neither, or an error (`"ok": false`).
function M.prefer_list(data)
    if type(data) ~= "table" or data.ok == false then return nil end
    if type(data.preferences) == "table" then data = data.preferences end
    local out = {}
    local function add(id, p)
        if type(p) == "table" then p = p.profile_id end
        local okp, n = product_id_ok(id)
        if okp and M.profile_id_ok(p) then out[n] = p end
    end
    if data[1] ~= nil then
        for _, e in ipairs(data) do
            if type(e) == "table" then add(e.product_id, e.profile_id) end
        end
    else
        for k, v in pairs(data) do
            if type(k) == "string" and k:match("^%d+$") then add(k, v) end
        end
    end
    return out
end

--- `listen --stop` (exits 0 when none runs).
function M.listen_stop_args() return { "listen", "--stop" } end

--- What `listen --status` printed: "dormant", "active" (`active <id>`), "paused" (`paused`, `paused <pid>` or
--- `paused <pid>,<pid>...`) or "not running"; nil for anything else (no daemon, one without --status). Callers treat
--- nil as not running: starting one more is harmless (single-instance).
function M.listen_state(text)
    for _, line in ipairs(lines(text or "")) do
        local l = line:lower():match("^%s*(.-)%s*$")
        if l == "dormant" or l == "not running" or l == "paused" then return l end
        local s = l:match("^(active)%s+%S+$")
        if s then return s end
        local pids = l:match("^paused%s+(%S+)$")
        if pids and ((pids .. ","):gsub("%d+,", "")) == "" then return "paused" end -- (every item a number)
    end
    return nil
end

--- Whether the listener should run: Replace Ubisoft Connect is on and at least one account is signed in.
function M.listener_wanted(runtime_active, account_count)
    return runtime_active == true and (tonumber(account_count) or 0) > 0
end

-- ── Validation ───────────────────────────────────────────────────────────────────────────────────────────────────

--- A Ubisoft profile id: ASCII letters, digits and `-` (a UUID is), not starting with `-` (never a flag), ≤ 64 chars.
function M.profile_id_ok(s)
    return type(s) == "string" and #s <= 64 and s:match("^[%w][%w%-]*$") ~= nil and not s:find("[\128-\255]")
end

--- A plain X.Y.Z version (plugin.json, release tags).
function M.version_ok(v)
    return type(v) == "string" and #v <= 32 and v:match("^%d+%.%d+%.%d+$") ~= nil
end

local RESERVED = { CON = 1, PRN = 1, AUX = 1, NUL = 1 }
for i = 1, 9 do RESERVED["COM" .. i], RESERVED["LPT" .. i] = 1, 1 end

--- A folder name for a game: ASCII letters, digits and a few punctuation marks, nothing Windows or cmd.exe treats
--- specially, at most 64 characters; `fallback` when nothing is left.
function M.safe_game_name(name, fallback)
    local s = tostring(name or ""):gsub("[^%w %-_%.,'()&!+]", " ")
    s = s:gsub("%s+", " "):gsub("^[%s%.]+", ""):sub(1, 64):gsub("[%s%.]+$", "")
    if s == "" then s = tostring(fallback or "Game") end
    if RESERVED[s:upper()] then s = s .. "_" end
    return s
end

--- `dir` cleaned up as an install folder (`D:\Games\UNO`), or nil and why not: an absolute local or UNC path, not a
--- drive root, no `..`, nothing cmd.exe or PowerShell would choke on.
function M.install_dir(dir)
    dir = tostring(dir or ""):gsub("^%s+", ""):gsub("%s+$", ""):gsub("/", "\\")
    if dir == "" then return nil, "Choose a folder to install into." end
    if not M.cmd_arg_ok(dir) or dir:find('[<>|?*]') or M.has_curly_quote(dir) then
        return nil, 'The folder name can\'t contain " % < > | ? * \226\128\152 \226\128\153 \226\128\154 \226\128\155 or control characters.'
    end
    local unc_rest = dir:match("^\\\\[^\\]+\\[^\\]+(.*)$")
    local rest = dir:match("^%a:(\\.*)$") or unc_rest
    if not rest then return nil, "Use a full path, such as C:\\Games\\UNO." end
    if rest:find(":", 1, true) then return nil, "The folder name can't contain ':'." end
    dir = dir:gsub("\\+$", "")
    if dir:match("^%a:$") or (unc_rest and not unc_rest:find("[^\\]")) then return nil, "Choose a folder, not the root of a drive." end
    for seg in (dir .. "\\"):gmatch("([^\\]*)\\") do
        if seg == ".." or seg == "." then return nil, "The path can't contain '.' or '..' folders." end
    end
    return dir
end

function M.basename(path) return (tostring(path):match("([^\\/]+)$")) or tostring(path) end
function M.dirname(path) return (tostring(path):match("^(.*)[\\/][^\\/]*$")) or "" end

-- ── Avatars ──────────────────────────────────────────────────────────────────────────────────────────────────────

M.AVATAR_URL = "https://ubisoft-avatars.akamaized.net/%s/default_146_146.png" -- public, no sign-in
M.AVATAR_MAX_BYTES = 1048576

--- Downloads `profile_id`'s avatar (TLS 1.2, 8 s, no redirects) and, if it is a PNG/JPEG ≤ AVATAR_MAX_BYTES, writes
--- it to `out_file` as a data: URL. Prints `ok`, `http <status>`, `redirect`, `bad` or `offline`.
function M.avatar_fetch_command(profile_id, out_file)
    assert(M.profile_id_ok(profile_id), "bad profile id")
    return M.encoded_powershell(table.concat({
        "$ProgressPreference = 'SilentlyContinue'",
        "[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12",
        "$o = " .. M.ps_quote(out_file) .. "; $t = $o + '.part'",
        "try {",
        "  [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($o))",
        "  Invoke-WebRequest -UseBasicParsing -TimeoutSec 8 -MaximumRedirection 0 -Uri " .. M.ps_quote(M.AVATAR_URL:format(profile_id)) .. " -OutFile $t -ErrorAction Stop",
        "  $b = [IO.File]::ReadAllBytes($t); Remove-Item -LiteralPath $t -Force",
        "  $m = $null",
        "  if ($b.Length -ge 8 -and $b[0] -eq 137 -and $b[1] -eq 80 -and $b[2] -eq 78 -and $b[3] -eq 71) { $m = 'image/png' }",
        "  elseif ($b.Length -ge 4 -and $b[0] -eq 255 -and $b[1] -eq 216 -and $b[2] -eq 255) { $m = 'image/jpeg' }",
        "  if ($m -and $b.Length -le " .. M.AVATAR_MAX_BYTES .. ") {",
        "    [IO.File]::WriteAllText($t, 'data:' + $m + ';base64,' + [Convert]::ToBase64String($b))",
        "    Move-Item -LiteralPath $t -Destination $o -Force; 'ok'",
        "  } else { 'bad' }",
        "} catch {",
        "  Remove-Item -LiteralPath $t -Force -ErrorAction SilentlyContinue",
        "  $s = $null; try { $s = [int]$_.Exception.Response.StatusCode } catch {}",
        "  if ($_.FullyQualifiedErrorId -like 'MaximumRedirectExceeded*') { 'redirect' }",
        "  elseif ($s) { 'http ' + $s } else { 'offline' }",
        "}",
    }, "\n"))
end

--- avatar_fetch_command's answer: "ok", "missing" (no such avatar, a redirect, not an image) or "offline".
function M.avatar_result(text)
    for _, line in ipairs(lines(text or "")) do
        local l = line:match("^%s*(.-)%s*$")
        if l == "ok" then return "ok" end
        if l == "bad" or l == "redirect" or l:match("^http 4%d%d$") then return "missing" end
        if l == "offline" or l:match("^http %d+$") then return "offline" end
    end
    return "offline"
end

--- Whether `s` is a data: URL avatar_fetch_command wrote (it ends up in an <img src>).
function M.avatar_data_url_ok(s)
    return type(s) == "string" and #s < M.AVATAR_MAX_BYTES * 2
        and (s:match("^data:image/png;base64,[%w+/]+=*$") or s:match("^data:image/jpeg;base64,[%w+/]+=*$")) ~= nil
end

-- ── Background job events ────────────────────────────────────────────────────────────────────────────────────────

--- A job file's text, reading at most `head_bytes` from the start (InstallStarted) and `tail_bytes` from the end (the
--- newest events; its first, partial line dropped). nil when the file can't be opened.
function M.read_job_window(path, head_bytes, tail_bytes)
    local f = io.open(path, "rb")
    if not f then return nil end
    local size = f:seek("end") or 0
    head_bytes, tail_bytes = head_bytes or 4096, tail_bytes or 65536
    f:seek("set", 0)
    local text
    if size <= head_bytes + tail_bytes then
        text = f:read("*a") or ""
    else
        local head = (f:read(head_bytes) or ""):match("^(.*\n)") or ""
        f:seek("set", size - tail_bytes)
        text = head .. ((f:read(tail_bytes) or ""):match("\n(.*)$") or "")
    end
    f:close()
    return text
end

--- daisy-daemon's install/update/uninstall NDJSON summarised: lines are classified by their leading "type" and only
--- the newest of each kind decoded (`decode`: a JSON decoder); a torn last line is skipped. Returns { started, phase,
--- progress, finished, warnings (newest 3), warning_count, failures (newest 3 {path, error}), failed_files, percent }.
function M.job_summary(text, decode)
    local by_type = {}
    for _, line in ipairs(lines(text or "")) do
        local t = line:match('^%s*{%s*"type"%s*:%s*"(%a+)"')
        if t then
            by_type[t] = by_type[t] or {}
            table.insert(by_type[t], line)
        end
    end
    local function newest(t, want)
        local l, got = by_type[t] or {}, {}
        for i = #l, 1, -1 do
            local okd, v = pcall(decode, l[i])
            if okd and type(v) == "table" then
                got[#got + 1] = v
                if #got >= (want or 1) then break end
            end
        end
        return got
    end
    local s = {
        started = newest("InstallStarted")[1],
        phase = (newest("Phase")[1] or {}).phase,
        progress = newest("Progress")[1],
        finished = newest("InstallFinished")[1] or newest("UninstallFinished")[1],
        warning_count = #(by_type.Warning or {}),
        failed_files = #(by_type.FileFailed or {}),
        warnings = {},
        failures = {},
    }
    for i, w in ipairs(newest("Warning", 3)) do s.warnings[i] = tostring(w.message) end
    for i, f in ipairs(newest("FileFailed", 3)) do s.failures[i] = { path = f.path, error = f.error } end
    local p, st = s.progress or {}, s.started or {}
    local function num(v) return tonumber(v) or 0 end
    local dl_total = num(p.download_total ~= nil and p.download_total or st.download_total)
    local bytes_total = num(p.bytes_total ~= nil and p.bytes_total or st.bytes_total)
    local pct = 0
    if s.finished and s.finished.ok then pct = 100
    elseif dl_total > 0 then pct = num(p.downloaded) * 100 / dl_total
    elseif bytes_total > 0 then pct = num(p.written) * 100 / bytes_total end
    s.percent = math.max(0, math.min(100, pct))
    return s
end

return M
