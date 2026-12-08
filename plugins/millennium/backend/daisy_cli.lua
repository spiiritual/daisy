-- Pure helpers for talking to daisy-daemon's command line: JSON output handling, quoting, command building and the
-- library mapping. No Millennium modules here, so this file runs under any Lua 5.1/LuaJIT (see tests/test_backend.py).

local M = {}

local function lines(text)
    local out = {}
    for line in (text .. "\n"):gmatch("(.-)\r?\n") do
        out[#out + 1] = line
    end
    return out
end

--- The JSON document in a `--json` command's stdout: from the first line that starts with `{` or `[` to the end
--- (daisy-daemon prints one line; anything before it, such as a stray log line, is skipped). nil if there is none.
function M.json_payload(text)
    for _, line in ipairs(lines(text or "")) do
        local s = line:match("^%s*([%[{].*)$")
        if s then
            local start = (text):find(s, 1, true)
            return (text:sub(start):gsub("%s+$", ""))
        end
    end
    return nil
end

local ART_FROM_UBISOFT = { capsule = "thumb_image", hero = "background_image", logo = "logo_image", icon = "icon_image" }

--- The frontend's games from `daisy-daemon library --json` (`library.games`), with `catalog.json` overrides applied.
---
--- Each game keeps daisy-daemon's fields (product_id, name, owned, installed, install_dir, exe, app_id, steam_app_id,
--- platform, accounts, publisher, brand, *_image) and gains `developer` (the publisher) and `art`: Ubisoft's own images,
--- but only for games without a Steam counterpart (Steam's art for `steam_app_id` fits Steam's layouts better).
---
--- `catalog.products["<product id>"]` may override `name`, `steam_app_id`, `developer`, `art` (merged key by key),
--- or `hidden = true` to leave the game out. The catalog adds no games of its own.
function M.library_games(library_games, catalog)
    local products = (catalog and catalog.products) or {}
    local out = {}
    for _, g in ipairs(library_games or {}) do
        local id = tonumber(g.product_id)
        local o = products[tostring(id)] or {}
        if id and not o.hidden then
            local game = {}
            for k, v in pairs(g) do game[k] = v end
            game.product_id = id
            game.installed = g.installed and true or false
            game.owned = g.owned ~= false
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

--- Installed games (`daisy-daemon games --json`) in the shape of `library --json` games, for an older or failing
--- `library`: no ownership, no Ubisoft metadata.
function M.installed_as_library(installed)
    local out = {}
    for _, g in ipairs(installed or {}) do
        out[#out + 1] = {
            product_id = g.product_id, name = g.name, installed = true, owned = false,
            install_dir = g.install_dir, exe = g.exe, platform = "ubisoft", accounts = {},
        }
    end
    return out
end

-- Every character PowerShell accepts as a single quote: ' and U+2018..U+201B (‘ ’ ‚ ‛), as UTF-8.
local PS_SINGLE_QUOTES = { "'", "\226\128\152", "\226\128\153", "\226\128\154", "\226\128\155" }

--- `s` as a PowerShell single-quoted string literal. PowerShell ends a '…' string at any of its single-quote
--- characters, curly ones included, so each of them is doubled (a doubled quote is a literal quote).
function M.ps_quote(s)
    s = tostring(s)
    for _, q in ipairs(PS_SINGLE_QUOTES) do s = s:gsub(q, q .. q) end
    return "'" .. s .. "'"
end

--- Whether `s` contains one of PowerShell's curly single quotes (U+2018..U+201B).
function M.has_curly_quote(s)
    return tostring(s):find("\226\128[\152-\155]") ~= nil
end

--- `s` as a cmd.exe double-quoted argument (paths can't contain `"` on Windows; reject them anyway).
function M.cmd_quote(s)
    s = tostring(s)
    assert(not s:find('"', 1, true), "argument contains a double quote")
    return '"' .. s .. '"'
end

--- A cmd.exe command line that starts `exe args...` fully detached and prints its PID.
---
--- Millennium's `utils.exec` runs `cmd.exe /c <cmd>` and reads its stdout pipe to EOF, so a child that inherits the
--- pipe (`start /b`, plain `start`, `io.popen`) blocks the Lua VM for the game's whole lifetime. `Start-Process`
--- goes through ShellExecuteEx, which does not inherit handles: the call returns as soon as PowerShell prints the PID.
function M.detached_spawn_command(exe, args, working_dir)
    local quoted = {}
    for i, a in ipairs(args or {}) do quoted[i] = M.ps_quote(a) end
    local ps = "$p = Start-Process -FilePath " .. M.ps_quote(exe)
    if #quoted > 0 then ps = ps .. " -ArgumentList " .. table.concat(quoted, ",") end
    if working_dir and working_dir ~= "" then ps = ps .. " -WorkingDirectory " .. M.ps_quote(working_dir) end
    ps = ps .. " -WindowStyle Hidden -PassThru; $p.Id"
    assert(not ps:find('"', 1, true), "PowerShell command must not contain double quotes")
    return 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -Command "' .. ps .. '"'
end

--- The PID PowerShell printed, or nil.
function M.parse_pid(text)
    for _, line in ipairs(lines(text or "")) do
        local pid = line:match("^%s*(%d+)%s*$")
        if pid then return tonumber(pid) end
    end
    return nil
end

--- `tasklist` filtered to one PID, CSV without header.
function M.tasklist_command(pid)
    return 'tasklist /FI "PID eq ' .. math.floor(tonumber(pid)) .. '" /NH /FO CSV'
end

--- Whether `tasklist_command(pid)` output shows `pid` alive, optionally requiring the image name
--- (case-insensitive) so a recycled PID isn't mistaken for our process.
function M.tasklist_has(text, pid, image)
    for _, line in ipairs(lines(text or "")) do
        local name, p = line:match('^"([^"]+)","(%d+)"')
        if name and tonumber(p) == tonumber(pid) then
            return image == nil or name:lower() == tostring(image):lower()
        end
    end
    return false
end

function M.taskkill_command(pid)
    return "taskkill /PID " .. math.floor(tonumber(pid)) .. " /T /F"
end

-- ── Background jobs (install / uninstall) ───────────────────────────────────────────────────────────────────────

--- `s` (UTF-8) as UTF-16LE bytes, what PowerShell's `-EncodedCommand` expects. Invalid bytes become U+FFFD.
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

--- A cmd.exe command line running the PowerShell `script`, passed as `-EncodedCommand` so no quoting can break it.
function M.encoded_powershell(script)
    return "powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -EncodedCommand "
        .. M.base64(M.utf16le(script))
end

--- Whether `s` can be a double-quoted cmd.exe argument: no `"`, no `%` (cmd expands variables even inside quotes),
--- no control characters.
function M.cmd_arg_ok(s)
    s = tostring(s)
    return s ~= "" and not s:find('["%%%c]')
end

--- A cmd.exe command line that starts `"exe" args... > out_file 2> err_file` in the background (hidden, detached,
--- ShellExecute so no handle is inherited) and prints "<pid> <start>": the PID of the `cmd.exe` that runs it and that
--- process's start time (`StartTime.ToFileTimeUtc()`, which tells it apart from a later process reusing the PID).
--- Killing that PID's tree stops the job; the process is alive exactly as long as the job.
function M.job_spawn_command(exe, args, out_file, err_file)
    local parts = { M.cmd_quote(exe) }
    for _, a in ipairs(args or {}) do
        assert(M.cmd_arg_ok(a), "argument not allowed: " .. tostring(a))
        parts[#parts + 1] = M.cmd_quote(a)
    end
    assert(M.cmd_arg_ok(exe) and M.cmd_arg_ok(out_file) and M.cmd_arg_ok(err_file), "path not allowed")
    -- `/s /c "<line>"`: cmd strips exactly the outer quotes, keeping every inner quoted path intact. `/v:off`: no
    -- delayed expansion, so a `!` in a path stays a `!`. `/d`: no AutoRun commands.
    local line = '/d /s /v:off /c "' .. table.concat(parts, " ") .. " > " .. M.cmd_quote(out_file) .. " 2> " .. M.cmd_quote(err_file) .. '"'
    local script = "$p = Start-Process -FilePath $env:ComSpec -ArgumentList " .. M.ps_quote(line)
        .. " -WorkingDirectory " .. M.ps_quote(M.dirname(exe) ~= "" and M.dirname(exe) or ".")
        .. " -WindowStyle Hidden -PassThru; [string]$p.Id + ' ' + $p.StartTime.ToFileTimeUtc()"
    return M.encoded_powershell(script)
end

--- The "<pid> <start>" job_spawn_command printed: the PID (a number) and the start time (a string: a FILETIME is
--- ~1.3e17, past what a Lua number holds exactly). nil if there is none.
function M.parse_pid_start(text)
    for _, line in ipairs(lines(text or "")) do
        local pid, start = line:match("^%s*(%d+)%s+(%d+)%s*$")
        if pid then return tonumber(pid), start end
    end
    return nil
end

--- Whether `s` is a well-formed Ubisoft profile id: ASCII letters, digits and `-` only (a UUID is), starting with a
--- letter or digit (so it can never read as a command-line flag), at most 64 characters.
function M.profile_id_ok(s)
    return type(s) == "string" and #s <= 64 and s:match("^[%w][%w%-]*$") ~= nil and not s:find("[\128-\255]")
end

--- Whether `v` is a plain X.Y.Z version (what plugin.json and release tags carry; updater.ps1 compares them).
function M.version_ok(v)
    return type(v) == "string" and #v <= 32 and v:match("^%d+%.%d+%.%d+$") ~= nil
end

--- The detached command (see job_spawn_command) that runs backend\runtime_setup.ps1: daisy-daemon `exe` as
--- administrator with `setup --json` (action "enable") or `setup --restore --json` (action "restore"), its outcome
--- written to `job_file`. The action is one of those two words; the script maps it to fixed daisy-daemon arguments.
function M.runtime_setup_spawn_command(script, exe, action, job_file, out_file, err_file)
    assert(action == "enable" or action == "restore", "bad action")
    return M.job_spawn_command("powershell.exe", {
        "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden",
        "-File", script, "-Daemon", exe, "-Action", action, "-JobFile", job_file,
    }, out_file, err_file)
end

--- The detached command (see job_spawn_command) that runs backend\updater.ps1 for the plugin in `plugin_dir`.
function M.updater_spawn_command(script, plugin_dir, out_file, err_file)
    return M.job_spawn_command("powershell.exe", {
        "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-WindowStyle", "Hidden",
        "-File", script, "-PluginDir", plugin_dir,
    }, out_file, err_file)
end

--- Ubisoft's public avatar CDN (no sign-in needed; a profile without its own picture gets Ubisoft's default one).
M.AVATAR_URL = "https://ubisoft-avatars.akamaized.net/%s/default_146_146.png"
M.AVATAR_MAX_BYTES = 1048576

--- A command that downloads `profile_id`'s avatar (8 s timeout) and, if it is a PNG or JPEG of at most
--- AVATAR_MAX_BYTES, writes it to `out_file` as a `data:` URL (text, so Lua never handles the image bytes). It prints
--- one line: `ok`, `http <status>` (the CDN answered with an error), `bad` (not an image / too big) or `offline`.
function M.avatar_fetch_command(profile_id, out_file)
    assert(M.profile_id_ok(profile_id), "bad profile id")
    local url = M.AVATAR_URL:format(profile_id)
    return M.encoded_powershell(table.concat({
        "$ProgressPreference = 'SilentlyContinue'",
        "[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12",
        "$o = " .. M.ps_quote(out_file) .. "; $t = $o + '.part'",
        "try {",
        "  [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($o))",
        -- No redirects: the picture must come from the avatar CDN itself (a 3xx counts as "missing").
        "  Invoke-WebRequest -UseBasicParsing -TimeoutSec 8 -MaximumRedirection 0 -Uri " .. M.ps_quote(url) .. " -OutFile $t -ErrorAction Stop",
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

--- What avatar_fetch_command printed: "ok", "missing" (the CDN has no such avatar, redirects elsewhere, or it isn't an image) or
--- "offline" (no answer: try again later, keep any older copy).
function M.avatar_result(text)
    for _, line in ipairs(lines(text or "")) do
        local l = line:match("^%s*(.-)%s*$")
        if l == "ok" then return "ok" end
        if l == "bad" or l == "redirect" or l:match("^http 4%d%d$") then return "missing" end
        if l == "offline" or l:match("^http %d+$") then return "offline" end
    end
    return "offline"
end

--- Whether `s` is a data: URL avatar_fetch_command wrote (and nothing else: it ends up in an <img src>).
function M.avatar_data_url_ok(s)
    return type(s) == "string" and #s < M.AVATAR_MAX_BYTES * 2
        and (s:match("^data:image/png;base64,[%w+/]+=*$") or s:match("^data:image/jpeg;base64,[%w+/]+=*$")) ~= nil
end

--- A cmd.exe command line that starts `"exe" login` (Ubisoft's sign-in page in daisy-daemon's own window) detached
--- and prints "<pid> <start>" like job_spawn_command. The window is left visible: it is the whole point.
function M.login_spawn_command(exe)
    assert(M.cmd_arg_ok(exe), "path not allowed")
    local dir = M.dirname(exe)
    return M.encoded_powershell("$p = Start-Process -FilePath " .. M.ps_quote(exe) .. " -ArgumentList 'login'"
        .. " -WorkingDirectory " .. M.ps_quote(dir ~= "" and dir or ".")
        .. " -PassThru; [string]$p.Id + ' ' + $p.StartTime.ToFileTimeUtc()")
end

--- The process name Get-Process reports for what Start-Process started from `exe` (`C:\x\daisy-daemon.exe` →
--- `daisy-daemon`; a `.cmd`/`.bat` script runs in `cmd`).
function M.process_name(exe)
    local base = M.basename(exe)
    if base:lower():match("%.cmd$") or base:lower():match("%.bat$") then return "cmd" end
    return (base:gsub("%.[eE][xX][eE]$", ""))
end

--- A command printing "<process name> <StartTime.ToFileTimeUtc()>" for `pid`, or nothing when there is no such
--- process (or its start time can't be read).
function M.process_check_command(pid)
    return M.encoded_powershell("$p = Get-Process -Id " .. math.floor(tonumber(pid))
        .. " -ErrorAction SilentlyContinue; if ($p) { $p.ProcessName + ' ' + $p.StartTime.ToFileTimeUtc() }")
end

--- Whether `process_check_command` output shows a process named `name` (case-insensitive, without .exe) that started
--- at exactly `start`: the process we spawned, not another one that got its PID later.
function M.process_is(text, name, start)
    if start == nil or start == "" then return false end
    for _, line in ipairs(lines(text or "")) do
        local n, s = line:match("^%s*(%S+)%s+(%d+)%s*$")
        if n then return n:lower() == tostring(name):lower() and s == tostring(start) end
    end
    return false
end

--- A job file's text for job_summary, reading at most `head_bytes` from the start (for InstallStarted) and
--- `tail_bytes` from the end (the newest events), so a long download's file isn't read whole every second. The tail's
--- first, partial line is dropped. nil when the file can't be opened.
function M.read_job_window(path, head_bytes, tail_bytes)
    local f = io.open(path, "rb")
    if not f then return nil end
    local size = f:seek("end") or 0
    head_bytes, tail_bytes = head_bytes or 4096, tail_bytes or 65536
    local text
    if size <= head_bytes + tail_bytes then
        f:seek("set", 0)
        text = f:read("*a") or ""
    else
        f:seek("set", 0)
        local head = (f:read(head_bytes) or ""):match("^(.*\n)") or ""
        f:seek("set", size - tail_bytes)
        local tail = (f:read(tail_bytes) or ""):match("\n(.*)$") or ""
        text = head .. tail
    end
    f:close()
    return text
end

--- The background job's events: daisy-daemon's NDJSON (`install`/`uninstall --json`) summarised for the frontend.
---
--- `decode` is a JSON decoder (Millennium's `json.decode`). The file can hold thousands of `Progress` lines, so lines
--- are only classified by their leading `"type"` and just the newest of each kind is decoded. A torn last line (still
--- being written) is skipped in favour of the one before it.
---
--- Returns { started, phase, progress, finished, warnings (newest 3 messages), warning_count, failures (newest 3
--- {path, error}), failed_files, percent (0-100) }; each of started/phase/progress/finished is nil until seen.
function M.job_summary(text, decode)
    local by_type = {}
    for _, line in ipairs(lines(text or "")) do
        local t = line:match('^%s*{%s*"type"%s*:%s*"(%a+)"')
        if t then
            by_type[t] = by_type[t] or {}
            local l = by_type[t]
            l[#l + 1] = line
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

local RESERVED = { CON = 1, PRN = 1, AUX = 1, NUL = 1, COM1 = 1, COM2 = 1, COM3 = 1, COM4 = 1, COM5 = 1, COM6 = 1,
    COM7 = 1, COM8 = 1, COM9 = 1, LPT1 = 1, LPT2 = 1, LPT3 = 1, LPT4 = 1, LPT5 = 1, LPT6 = 1, LPT7 = 1, LPT8 = 1, LPT9 = 1 }

--- A folder name for a game: ASCII letters, digits and a few punctuation marks (`Tom Clancy's Rainbow Six Siege`),
--- nothing Windows or cmd.exe treats specially, at most 64 characters; `fallback` when nothing is left.
function M.safe_game_name(name, fallback)
    local s = tostring(name or ""):gsub("[^%w %-_%.,'()&!+]", " ")
    s = s:gsub("%s+", " "):gsub("^[%s%.]+", ""):sub(1, 64):gsub("[%s%.]+$", "")
    if s == "" then s = tostring(fallback or "Game") end
    if RESERVED[s:upper()] then s = s .. "_" end
    return s
end

--- `dir` cleaned up as an install folder (`D:\Games\UNO`, no trailing slash), or nil and why not: an absolute local or
--- UNC path, not a drive root, no `..`, nothing cmd.exe or Windows would choke on.
function M.install_dir(dir)
    dir = tostring(dir or ""):gsub("^%s+", ""):gsub("%s+$", ""):gsub("/", "\\")
    if dir == "" then return nil, "Choose a folder to install into." end
    if not M.cmd_arg_ok(dir) or dir:find('[<>|?*]') or M.has_curly_quote(dir) then
        return nil, 'The folder name can\'t contain " % < > | ? * \226\128\152 \226\128\153 \226\128\154 \226\128\155 or control characters.'
    end
    local drive_rest = dir:match("^%a:(\\.*)$")
    local unc_rest = dir:match("^\\\\[^\\]+\\[^\\]+(.*)$")
    local rest = drive_rest or unc_rest
    if not rest then return nil, "Use a full path, such as C:\\Games\\UNO." end
    if rest:find(":", 1, true) then return nil, "The folder name can't contain ':'." end
    dir = dir:gsub("\\+$", "")
    if dir:match("^%a:$") or (unc_rest and not unc_rest:find("[^\\]")) then
        return nil, "Choose a folder, not the root of a drive."
    end
    for seg in (dir .. "\\"):gmatch("([^\\]*)\\") do
        if seg == ".." or seg == "." then return nil, "The path can't contain '.' or '..' folders." end
    end
    return dir
end

--- File name part of a Windows path.
function M.basename(path)
    return (tostring(path):match("([^\\/]+)$")) or tostring(path)
end

--- Directory part of a Windows path ("" when there is none).
function M.dirname(path)
    return (tostring(path):match("^(.*)[\\/][^\\/]*$")) or ""
end

return M
