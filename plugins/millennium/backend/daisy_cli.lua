-- Pure helpers for talking to daisy-daemon's command line: output parsing, quoting and command building.
-- No Millennium modules here, so this file runs under any Lua 5.1/LuaJIT (see tests/daisy_cli_test.py).

local M = {}

local function trim(s)
    return (s:gsub("^%s+", ""):gsub("%s+$", ""))
end

-- Drop ANSI colour sequences (a debug daisy-daemon logs to stderr with colours).
local function strip_ansi(s)
    return (s:gsub("\27%[[%d;]*m", ""))
end

local function lines(text)
    local out = {}
    for line in (text .. "\n"):gmatch("(.-)\r?\n") do
        out[#out + 1] = strip_ansi(line)
    end
    return out
end

--- Parse `daisy-daemon games`:
---   "  3352  UNO              C:\...\games\UNO"
---   "        exe: C:\...\UNO.exe"            (or "exe: <no executable found; use run --exe>")
--- Returns a list of { product_id, name, install_dir, exe }. Log lines and anything else are skipped.
function M.parse_games(text)
    local games, current = {}, nil
    for _, line in ipairs(lines(text or "")) do
        local id, name, dir = line:match("^%s*(%d+)%s+(.-)%s+(%a:[\\/].*)$")
        if id then
            current = { product_id = tonumber(id), name = trim(name), install_dir = trim(dir) }
            games[#games + 1] = current
        else
            local exe = line:match("^%s+exe:%s*(.-)%s*$")
            if exe and current then
                if exe ~= "" and exe:sub(1, 1) ~= "<" then current.exe = exe end
                current = nil
            end
        end
    end
    return games
end

--- Parse `daisy-daemon accounts`: "* <display name>   <username>   <profile uuid>" (`*` marks the default).
--- Only the display name, profile id and default flag are kept.
function M.parse_accounts(text)
    local accounts = {}
    for _, line in ipairs(lines(text or "")) do
        local mark, rest = line:match("^([%* ]) (.+)$")
        if mark then
            local before, profile = rest:match("^(.-)%s+(%x+%-%x+%-%x+%-%x+%-%x+)%s*$")
            if profile then
                -- `before` is "<display name padded to 24> <username>"; the display name is the first column.
                local display = trim(before:sub(1, 24))
                if display == "" then display = trim(before) end
                accounts[#accounts + 1] = { display_name = display, profile_id = profile, default = (mark == "*") }
            end
        end
    end
    return accounts
end

--- `s` as a PowerShell single-quoted string literal.
function M.ps_quote(s)
    return "'" .. tostring(s):gsub("'", "''") .. "'"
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

--- File name part of a Windows path.
function M.basename(path)
    return (tostring(path):match("([^\\/]+)$")) or tostring(path)
end

--- Directory part of a Windows path ("" when there is none).
function M.dirname(path)
    return (tostring(path):match("^(.*)[\\/][^\\/]*$")) or ""
end

--- Merge installed games with the catalog. Installed games come first (sorted by id); catalog entries marked
--- `owned` and not installed follow as install placeholders. Catalog names and art override install-dir names.
function M.merge_library(installed, catalog)
    local products = (catalog and catalog.products) or {}
    local seen, out = {}, {}
    local function meta(id) return products[tostring(id)] or {} end
    table.sort(installed, function(a, b) return a.product_id < b.product_id end)
    for _, g in ipairs(installed) do
        local m = meta(g.product_id)
        out[#out + 1] = {
            product_id = g.product_id,
            name = m.name or g.name,
            installed = true,
            install_dir = g.install_dir,
            exe = g.exe,
            art = m.art,
            steam_app_id = m.steam_app_id or m.steam_art_appid,
            developer = m.developer,
        }
        seen[g.product_id] = true
    end
    local ids = {}
    for k, m in pairs(products) do
        local id = tonumber(k)
        if id and m.owned and not seen[id] then ids[#ids + 1] = id end
    end
    table.sort(ids)
    for _, id in ipairs(ids) do
        local m = meta(id)
        out[#out + 1] = {
            product_id = id,
            name = m.name or ("Ubisoft product " .. id),
            installed = false,
            art = m.art,
            steam_app_id = m.steam_app_id or m.steam_art_appid,
            developer = m.developer,
            placeholder = m.placeholder and true or false,
        }
    end
    return out
end

return M
